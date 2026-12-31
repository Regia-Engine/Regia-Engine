// SPDX-License-Identifier: MPL-2.0
//! Parameterized character integration over [`FloorQuery`].
//!
//! Positions are feet positions, +Y is up. The controller owns no solver body and applies no
//! impulses: body-backed floor samples are rejected. A host supplies obstacle collision through
//! [`WalkerMotion`] when its world contains walls or solver bodies; that hook must sweep the
//! character and treat every body as an obstacle. [`FloorMotion`] handles only floors and roofs.
//!
//! # Exact operation order
//!
//! All arithmetic is f32 with separate multiplication and addition roundings. On a valid tick:
//! 1. Select the requested posture if its `height*size + clearance` fits under the ceiling.
//! 2. Set `s` to 1, `size`, or `sqrt(size)` by [`SizeRule`]. The speed scale is
//!    `((max_speed * posture.speed_scale) * s) * slope_scale`. [`SlopeRule`] defines the last factor.
//!    Clamp the input by length to `input_limit`, then multiply X/Z by that scaled speed.
//! 3. Move horizontal velocity toward that target by at most
//!    `((acceleration * posture.acceleration_scale) * air_control) * dt`, using braking instead
//!    of acceleration for a zero input, and air_control=1 on the floor. [`VelocityRule`] defines
//!    whether this uses a radial length limit, independent axis limits or direct replacement.
//! 4. A grounded jump sets `vy = jump_speed * jump_size_scale`. Gravity is `ay = -gravity`.
//!    [`IntegrationRule`] specifies the separate kicks and drifts; the kick fraction is a parameter.
//!    The motion hook receives the start and proposed end before floor/roof resolution.
//! 5. Apply the horizontal boundary rule to the proposed position, canceling clamped velocity.
//!    Query current support at `start.y + floor_tolerance` and destination floors at the start elevation plus `step_up*size` (grounded) or the higher endpoint
//!    (airborne), so falling across a layer cannot select a lower floor after crossing it. A floor
//!    is walkable when `normal.y >= min_floor_normal_y`. Grounded non-jumping motion follows within
//!    `[-snap_down*size, step_up*size]`; airborne downward motion lands on a crossed floor.
//!    Set feet.y to floor.y and vy=0; only an airborne arrival emits [`LandingImpact`].
//! 6. A roof crossing clamps feet.y to `roof - height*size - clearance` and cancels positive vy.
//!    Advance yaw by `input.yaw_rate*dt` with [`YawRule`].
//!
//! All force, size, posture and tolerance values are parameters. [`CharacterPolicy`] is the full-step
//! escape hatch for a different operation ordering or a game-specific function. No damage policy
//! or game tuning is part of this module. Inputs, parameters and candidate results are checked;
//! an error leaves the original state unchanged.
//!
//! [`WalkerParams::options`] switches single steps of this order to other rules: gravity on the floor,
//! commands along the body axes, separate ground, rising and falling settings, impulse jumps, falling
//! drag, contact along the floor normal, a full orientation state and unlimited terrain. The order above
//! holds bit for bit at the default options; [`options`] gives the order with options.

use super::{CharacterPolicy, StepTick};
use crate::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::query::floor::{FloorKind, FloorQuery, FloorSample};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

pub mod options;
pub use options::{
    AccelerationRule, CommandFrame, ConditionRule, ContactRule, ControlKick, ControlParams, FallDragRule,
    GravityRule, JumpRule, NonFiniteVelocityRule, RotationRule, SlopeCommand, TerrainLimits, TiltParams,
    TurnParams, WalkerAttitude, WalkerOptions,
};

/// Posture selected for a character's clearance and speed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Posture {
    /// Full upright height.
    #[default]
    Standing,
    /// Reduced height while crouching.
    Crouching,
    /// Lowest profile, lying close to the floor.
    Prone,
}

/// The split of one velocity/position integration tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationRule {
    /// `v1=v+a*(dt*f); p1=p+v1*dt; v2=v1+a*(dt*(1-f))`.
    #[default]
    KickDriftKick,
    /// `p1=p+v*(dt*f); v1=v+a*dt; p2=p1+v1*(dt*(1-f))`.
    DriftKickDrift,
    /// `v1=v+a*dt; p1=p+v1*dt`.
    SemiImplicit,
}

/// How a dimensionless size changes movement speed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeRule {
    /// Speed does not change with size.
    #[default]
    None,
    /// Multiply by size.
    Linear,
    /// Multiply by the provider's square root of size.
    SquareRoot,
}

/// Speed scaling on a floor with upward normal `n` and normalized horizontal input `d`.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SlopeRule {
    /// No slope speed scaling.
    #[default]
    None,
    /// Multiply by `n.y`.
    NormalY,
    /// `clamp(offset + factor*(d.x*n.x + d.z*n.z), min, max)`.
    Directional {
        /// Flat-ground multiplier.
        offset: f32,
        /// Signed multiplier on the input-normal dot product.
        factor: f32,
        /// Smallest allowed multiplier.
        min: f32,
        /// Largest allowed multiplier.
        max: f32,
    },
}

/// How horizontal velocity approaches desired velocity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VelocityRule {
    /// Limit the length of the change vector to acceleration times dt.
    #[default]
    Radial,
    /// Limit each horizontal component independently.
    PerAxis,
    /// Replace horizontal velocity directly with desired velocity.
    Desired,
}

/// How horizontal coordinates are kept inside a finite domain.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum BoundaryRule {
    /// Unbounded coordinates.
    #[default]
    None,
    /// Clamp feet to the rectangle and zero velocity on axes that crossed it.
    Clamp {
        /// Lower X/Z corner, inclusive.
        min: [f32; 2],
        /// Upper X/Z corner, inclusive.
        max: [f32; 2],
    },
    /// Wrap to `[min, max)` with `lo + ((x-lo) - floor((x-lo)/width)*width)`.
    Wrap {
        /// Lower X/Z corner, inclusive.
        min: [f32; 2],
        /// Upper X/Z corner, exclusive.
        max: [f32; 2],
    },
}

/// How accumulated yaw is bounded.
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum YawRule {
    /// Keep accumulated yaw unchanged apart from input integration.
    #[default]
    Unbounded,
    /// Clamp to an inclusive interval.
    Clamp {
        /// Lower angle in radians.
        min: f32,
        /// Upper angle in radians.
        max: f32,
    },
    /// Wrap to a half-open interval.
    Wrap {
        /// Lower angle in radians.
        min: f32,
        /// Upper angle in radians.
        max: f32,
    },
}

/// Dimensions and movement factors for one posture at unit size.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostureParams {
    /// Height above the feet in meters.
    pub height: f32,
    /// Additional ceiling clearance in meters.
    pub clearance: f32,
    /// Multiplier on speed.
    pub speed_scale: f32,
    /// Multiplier on acceleration and braking.
    pub acceleration_scale: f32,
}

/// Settings for the three posture choices.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Postures {
    /// Upright settings.
    pub standing: PostureParams,
    /// Crouching settings.
    pub crouching: PostureParams,
    /// Prone settings.
    pub prone: PostureParams,
}
impl Postures {
    /// Settings for `posture`.
    pub const fn get(&self, posture: Posture) -> PostureParams {
        match posture {
            Posture::Standing => self.standing,
            Posture::Crouching => self.crouching,
            Posture::Prone => self.prone,
        }
    }
}
impl Default for Postures {
    /// Unit standing height, half-height crouch and quarter-height prone; all speed factors are one.
    fn default() -> Self {
        let standing = PostureParams {
            height: 1.0,
            clearance: 0.0,
            speed_scale: 1.0,
            acceleration_scale: 1.0,
        };
        Self {
            standing,
            crouching: PostureParams {
                height: 0.5,
                ..standing
            },
            prone: PostureParams {
                height: 0.25,
                ..standing
            },
        }
    }
}

/// Settings of the character family; distances use meters and time uses seconds.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WalkerParams {
    /// Maximum horizontal speed before posture, size and slope multipliers.
    pub max_speed: f32,
    /// Acceleration toward a nonzero desired velocity.
    pub acceleration: f32,
    /// Acceleration toward rest.
    pub braking: f32,
    /// Acceleration multiplier while airborne.
    pub air_control: f32,
    /// Downward acceleration magnitude, nonnegative.
    pub gravity: f32,
    /// Upward jump speed before size scaling.
    pub jump_speed: f32,
    /// Maximum upward floor step at unit size.
    pub step_up: f32,
    /// Maximum downward floor-following reach at unit size.
    pub snap_down: f32,
    /// Minimum upward normal component for a walkable floor, in `[0,1]`.
    pub min_floor_normal_y: f32,
    /// Distance tolerance for floor crossing and support tests.
    pub floor_tolerance: f32,
    /// Maximum input-vector length; one gives a conventional analog stick.
    pub input_limit: f32,
    /// Minimum positive character size accepted by the step.
    pub min_size: f32,
    /// Maximum character size accepted by the step.
    pub max_size: f32,
    /// Maximum accepted tick duration; prevents an accidental unbounded simulation advance.
    pub max_dt: f32,
    /// Integration split; 0.5 gives equal half-steps.
    pub split_fraction: f32,
    /// Integration operation ordering.
    pub integration: IntegrationRule,
    /// Horizontal approach rule.
    pub velocity_rule: VelocityRule,
    /// Size-to-speed rule.
    pub size_rule: SizeRule,
    /// Size-to-jump rule.
    pub jump_size_rule: SizeRule,
    /// Slope speed rule.
    pub slope_rule: SlopeRule,
    /// Posture dimensions and movement factors.
    pub postures: Postures,
    /// Horizontal domain rule.
    pub boundary: BoundaryRule,
    /// Yaw domain rule.
    pub yaw_rule: YawRule,
    /// Opt-in rules; the default changes nothing.
    pub options: WalkerOptions,
}
impl Default for WalkerParams {
    /// Neutral unit body: no speed, forces, jump, steps or snap; one-second maximum tick,
    /// unit input and size, equal kick halves, radial velocity control and no slope scaling.
    fn default() -> Self {
        Self {
            max_speed: 0.0,
            acceleration: 0.0,
            braking: 0.0,
            air_control: 1.0,
            gravity: 0.0,
            jump_speed: 0.0,
            step_up: 0.0,
            snap_down: 0.0,
            min_floor_normal_y: 0.5,
            floor_tolerance: 0.0,
            input_limit: 1.0,
            min_size: 0.125,
            max_size: 8.0,
            max_dt: 1.0,
            split_fraction: 0.5,
            integration: IntegrationRule::default(),
            velocity_rule: VelocityRule::default(),
            size_rule: SizeRule::None,
            jump_size_rule: SizeRule::None,
            slope_rule: SlopeRule::None,
            postures: Postures::default(),
            boundary: BoundaryRule::None,
            yaw_rule: YawRule::Unbounded,
            options: WalkerOptions::default(),
        }
    }
}

/// One tick's command; movement is in world X/Z and yaw does not rotate it, unless
/// [`CommandFrame::Body`] selects the body axes.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WalkerInput {
    /// Desired horizontal direction; its length preserves analog input up to `input_limit`.
    /// World `[x, z]`, or `[lateral, forward]` with [`CommandFrame::Body`].
    pub movement: [f32; 2],
    /// Requested posture, subject to clearance.
    pub posture: Posture,
    /// Positive dimensionless body size.
    pub size: f32,
    /// Jump edge; only a grounded character can jump.
    pub jump: bool,
    /// Signed yaw velocity in radians per second; not read by [`RotationRule::Attitude`].
    pub yaw_rate: f32,
    /// Condition factor on every speed, acceleration and steering gain, independent of `size`. One is
    /// full condition and zero stops all control; [`ConditionRule`] sets the accepted range.
    pub condition: f32,
    /// Steering command for [`RotationRule::Attitude`]; one asks for the full yaw rate.
    pub turn: f32,
    /// Pitch command for [`RotationRule::Attitude`].
    pub aim: f32,
}
impl Default for WalkerInput {
    fn default() -> Self {
        Self {
            movement: [0.0; 2],
            posture: Posture::Standing,
            size: 1.0,
            jump: false,
            yaw_rate: 0.0,
            condition: 1.0,
            turn: 0.0,
            aim: 0.0,
        }
    }
}

/// Persistent character state; all fields participate in snapshots and state hashing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WalkerState {
    /// World-space feet position.
    pub position: Vec3,
    /// World-space velocity in meters per second.
    pub velocity: Vec3,
    /// Facing angle in radians.
    pub yaw: f32,
    /// Active posture after the last clearance test.
    pub posture: Posture,
    /// Grounded after the last tick.
    pub grounded: bool,
    /// Support sample after the last tick, or none while airborne.
    pub floor: Option<FloorSample>,
    /// Orientation and angular rates with [`RotationRule::Attitude`], none otherwise. A tick under that
    /// rule starts from a level body at `yaw` when this is none.
    pub attitude: Option<WalkerAttitude>,
}
impl Default for WalkerState {
    fn default() -> Self {
        Self {
            position: Vec3::ZERO,
            velocity: Vec3::ZERO,
            yaw: 0.0,
            posture: Posture::Standing,
            grounded: false,
            floor: None,
            attitude: None,
        }
    }
}

/// A landing event; the host decides sounds, effects and damage independently.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LandingImpact {
    /// Nonnegative speed approaching the floor along its normal, `max(-velocity.dot(normal),0)`.
    pub speed: f32,
    /// Upward unit floor normal.
    pub normal: Vec3,
}

/// Observable outcome of a successful character tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WalkerReport {
    /// First contact after free fall or jumping; not emitted on ordinary floor following. With
    /// [`ContactRule::Normal`] a contact that does not come to rest reports again on the next one.
    pub landing: Option<LandingImpact>,
    /// A grounded jump was launched.
    pub jumped: bool,
    /// A ceiling canceled upward movement.
    pub ceiling_hit: bool,
    /// The requested posture did not fit under the ceiling.
    pub posture_blocked: bool,
    /// A requested floor rise exceeded the step limit or was too steep.
    pub blocked: bool,
}

/// Invalid tick data; the state is unchanged on error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalkerError {
    /// Nonfinite, nonpositive or excessive duration (`character_bad_dt`).
    BadDt,
    /// Invalid settings (`character_bad_params`).
    BadParams,
    /// Nonfinite command or size outside the configured range (`character_bad_input`).
    BadInput,
    /// Nonfinite saved state (`character_bad_state`).
    BadState,
    /// Nonfinite query, motion or arithmetic output (`character_bad_result`).
    BadResult,
}
impl WalkerError {
    /// Stable lowercase protocol code.
    pub const fn code(self) -> &'static str {
        match self {
            Self::BadDt => "character_bad_dt",
            Self::BadParams => "character_bad_params",
            Self::BadInput => "character_bad_input",
            Self::BadState => "character_bad_state",
            Self::BadResult => "character_bad_result",
        }
    }
}
impl core::fmt::Display for WalkerError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.code())
    }
}
impl std::error::Error for WalkerError {}

/// A proposed kinematic move, before layered floor and roof resolution.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WalkerMove {
    /// Original feet position.
    pub start: Vec3,
    /// Proposed feet position, rewritten by collision.
    pub position: Vec3,
    /// Velocity after integration, rewritten by collision.
    pub velocity: Vec3,
    /// Current total body height, including clearance.
    pub height: f32,
    /// Tick duration in seconds.
    pub dt: f32,
}

/// Obstacle sweep seam. Implementors stop at walls and bodies without applying solver impulses.
///
/// Body surfaces are obstacles, never moving support. The hook may use the world's query API;
/// floor heights still come exclusively from the `FloorQuery` passed to [`step_with_motion`].
pub trait WalkerMotion {
    /// Constrain a move; reject invalid or unavailable geometry with an error.
    fn constrain(&self, movement: &mut WalkerMove, tick: StepTick<'_>) -> Result<(), WalkerError>;
}

/// No horizontal obstacles; only the family floor and ceiling queries constrain movement.
#[derive(Clone, Copy, Debug, Default)]
pub struct FloorMotion;
impl WalkerMotion for FloorMotion {
    fn constrain(&self, _: &mut WalkerMove, _: StepTick<'_>) -> Result<(), WalkerError> {
        Ok(())
    }
}

impl<Q: FloorQuery + ?Sized> CharacterPolicy<Q> for WalkerParams {
    type State = WalkerState;
    type Input = WalkerInput;
    type Output = Result<WalkerReport, WalkerError>;
    fn step(
        &self,
        context: &Q,
        state: &mut WalkerState,
        input: &WalkerInput,
        tick: StepTick<'_>,
    ) -> Self::Output {
        step(self, context, state, input, tick)
    }
}

fn finite(v: Vec3) -> bool {
    v.x.is_finite() && v.y.is_finite() && v.z.is_finite()
}
fn nonnegative(v: f32) -> bool {
    v.is_finite() && v >= 0.0
}
fn interval(lo: f32, hi: f32) -> bool {
    lo.is_finite() && hi.is_finite() && lo < hi && (hi - lo).is_finite()
}
impl WalkerParams {
    /// Check every parameter domain before loading settings or entering a tick.
    pub fn validate(&self) -> Result<(), WalkerError> {
        let scalars = [
            self.max_speed,
            self.acceleration,
            self.braking,
            self.air_control,
            self.gravity,
            self.jump_speed,
            self.step_up,
            self.snap_down,
            self.floor_tolerance,
            self.input_limit,
        ];
        if !scalars.into_iter().all(nonnegative)
            || !interval(0.0, self.max_dt)
            || !interval(0.0, self.min_size)
            || self.max_size < self.min_size
            || !self.max_size.is_finite()
            || !self.min_floor_normal_y.is_finite()
            || !(0.0..=1.0).contains(&self.min_floor_normal_y)
            || !self.split_fraction.is_finite()
            || !(0.0..=1.0).contains(&self.split_fraction)
        {
            return Err(WalkerError::BadParams);
        }
        for p in [
            self.postures.standing,
            self.postures.crouching,
            self.postures.prone,
        ] {
            if ![p.height, p.clearance, p.speed_scale, p.acceleration_scale]
                .into_iter()
                .all(nonnegative)
            {
                return Err(WalkerError::BadParams);
            }
        }
        if let SlopeRule::Directional {
            offset,
            factor,
            min,
            max,
        } = self.slope_rule
            && (!offset.is_finite()
                || !factor.is_finite()
                || !nonnegative(min)
                || !nonnegative(max)
                || min > max)
        {
            return Err(WalkerError::BadParams);
        }
        match self.boundary {
            BoundaryRule::None => {}
            BoundaryRule::Clamp { min, max } | BoundaryRule::Wrap { min, max } => {
                if !(interval(min[0], max[0]) && interval(min[1], max[1])) {
                    return Err(WalkerError::BadParams);
                }
            }
        }
        match self.yaw_rule {
            YawRule::Unbounded => {}
            YawRule::Clamp { min, max } | YawRule::Wrap { min, max } => {
                if !interval(min, max) {
                    return Err(WalkerError::BadParams);
                }
            }
        }
        self.options.validate()
    }
}

fn size_scale(math: &dyn DetMath, size: f32, rule: SizeRule) -> f32 {
    match rule {
        SizeRule::None => 1.0,
        SizeRule::Linear => size,
        SizeRule::SquareRoot => DetMath::sqrt(math, size),
    }
}
fn length2(math: &dyn DetMath, x: f32, z: f32) -> f32 {
    DetMath::sqrt(math, x * x + z * z)
}

/// The movement command shortened to `input_limit`, and its original length.
fn limited_command(p: &WalkerParams, input: &WalkerInput, math: &dyn DetMath) -> ([f32; 2], f32) {
    let len = length2(math, input.movement[0], input.movement[1]);
    let k = if len > p.input_limit {
        p.input_limit / len
    } else {
        1.0
    };
    ([input.movement[0] * k, input.movement[1] * k], len)
}

/// The slope speed factor for a unit horizontal direction, or zeros without a command.
fn slope_scale(rule: SlopeRule, normal: Vec3, direction: [f32; 2]) -> f32 {
    match rule {
        SlopeRule::None => 1.0,
        SlopeRule::NormalY => normal.y,
        SlopeRule::Directional {
            offset,
            factor,
            min,
            max,
        } => det_clamp(
            offset + factor * (direction[0] * normal.x + direction[1] * normal.z),
            min,
            max,
        ),
    }
}

/// Desired velocity before acceleration, using the speed and scaling equations in the module docs.
///
/// `normal` must be an upward unit normal and inputs must already satisfy [`WalkerParams::validate`]
/// and finite command checks. The returned Y component is zero. This is the world-frame equation at
/// `max_speed`: it reads neither [`WalkerParams::options`] nor [`WalkerInput::condition`].
#[must_use]
pub fn desired_velocity(
    p: &WalkerParams,
    input: &WalkerInput,
    posture: Posture,
    normal: Vec3,
    math: &dyn DetMath,
) -> Vec3 {
    world_velocity(p, input, posture, normal, p.max_speed, math)
}

fn world_velocity(
    p: &WalkerParams,
    input: &WalkerInput,
    posture: Posture,
    normal: Vec3,
    max_speed: f32,
    math: &dyn DetMath,
) -> Vec3 {
    let ([x, z], len) = limited_command(p, input, math);
    let direction = if len > 0.0 {
        [input.movement[0] / len, input.movement[1] / len]
    } else {
        [0.0; 2]
    };
    let slope = slope_scale(p.slope_rule, normal, direction);
    let speed = ((max_speed * p.postures.get(posture).speed_scale)
        * size_scale(math, input.size, p.size_rule))
        * slope;
    Vec3::new(x * speed, 0.0, z * speed)
}

/// The commanded velocity along the body axes `right` and `front`.
fn body_velocity(
    p: &WalkerParams,
    input: &WalkerInput,
    posture: Posture,
    normal: Vec3,
    set: &ControlParams,
    axes: (Vec3, Vec3),
    math: &dyn DetMath,
) -> Vec3 {
    let (right, front) = axes;
    let ([q, t], _) = limited_command(p, input, math);
    let world = right.scale(q) + front.scale(t);
    let len = length2(math, world.x, world.z);
    let direction = if len > 0.0 {
        [world.x / len, world.z / len]
    } else {
        [0.0; 2]
    };
    let slope = slope_scale(p.slope_rule, normal, direction);
    let posture_scale = p.postures.get(posture).speed_scale;
    let size = size_scale(math, input.size, p.size_rule);
    let scaled = |speed: f32| ((speed * posture_scale) * size) * slope;
    let along = if t >= 0.0 {
        set.forward_speed
    } else {
        set.reverse_speed
    };
    right.scale(q * scaled(set.lateral_speed)) + front.scale(t * scaled(along))
}

/// Limit a horizontal velocity's length to `cap`, preserving Y; `cap` must be finite and nonnegative.
/// The ratio is computed first, then multiplied into X/Z independently. A zero `cap` gives a zero ratio
/// for every length, including one whose square underflows to zero.
/// The horizontal squared length must be finite unless `cap` is zero; the checked step rejects larger
/// values.
#[must_use]
pub fn capped_velocity(v: Vec3, cap: f32, math: &dyn DetMath) -> Vec3 {
    if cap == 0.0 {
        return Vec3::new(v.x * 0.0, v.y, v.z * 0.0);
    }
    let len = length2(math, v.x, v.z);
    if len > cap {
        let k = cap / len;
        Vec3::new(v.x * k, v.y, v.z * k)
    } else {
        v
    }
}

/// The horizontal velocity change toward `target`, limited to `amount` by `rule`.
fn limited_change(v: Vec3, target: Vec3, amount: f32, rule: VelocityRule, math: &dyn DetMath) -> Vec3 {
    let delta = Vec3::new(target.x, 0.0, target.z) - Vec3::new(v.x, 0.0, v.z);
    match rule {
        VelocityRule::Desired => delta,
        VelocityRule::PerAxis => Vec3::new(
            det_clamp(delta.x, -amount, amount),
            0.0,
            det_clamp(delta.z, -amount, amount),
        ),
        VelocityRule::Radial => capped_velocity(delta, amount, math),
    }
}

/// `(target - v)*(1/dt)` limited to `cap` by `rule`; without support its Y component is zero.
fn inverse_step_acceleration(
    v: Vec3,
    target: Vec3,
    supported: bool,
    cap: f32,
    rule: VelocityRule,
    tick: StepTick<'_>,
) -> Result<Vec3, WalkerError> {
    let mut delta = target - v;
    if !supported {
        delta.y = 0.0;
    }
    let a = delta.scale(1.0 / tick.dt);
    match rule {
        VelocityRule::Desired => Ok(a),
        VelocityRule::PerAxis => Ok(Vec3::new(
            det_clamp(a.x, -cap, cap),
            det_clamp(a.y, -cap, cap),
            det_clamp(a.z, -cap, cap),
        )),
        VelocityRule::Radial if cap == 0.0 => Ok(Vec3::ZERO),
        VelocityRule::Radial => {
            let len = DetMath::sqrt(tick.math, a.dot(a));
            if !len.is_finite() {
                return Err(WalkerError::BadResult);
            }
            Ok(if len > cap { a.scale(cap / len) } else { a })
        }
    }
}

fn wrap(x: f32, lo: f32, hi: f32) -> f32 {
    let width = hi - lo;
    let d = x - lo;
    let out = lo + (d - (d / width).floor() * width);
    // A rounded value at the exclusive upper bound belongs to the next interval.
    if out >= hi || out < lo { lo } else { out }
}

fn checked_floor(
    q: &(impl FloorQuery + ?Sized),
    xz: [f32; 2],
    y: f32,
) -> Result<Option<FloorSample>, WalkerError> {
    if !y.is_finite() || !xz.iter().all(|v| v.is_finite()) {
        return Err(WalkerError::BadResult);
    }
    checked_sample(q.floor_under(xz, y))
}

/// Drop body-backed floors and refuse non-finite samples.
fn checked_sample(floor: Option<FloorSample>) -> Result<Option<FloorSample>, WalkerError> {
    if let Some(f) = floor {
        if !f.y.is_finite() || !f.normal.iter().all(|v| v.is_finite()) {
            return Err(WalkerError::BadResult);
        }
        if f.kind == FloorKind::Body {
            return Ok(None);
        }
    }
    Ok(floor)
}

/// One tick with floor/roof collision only; use [`step_with_motion`] for obstacle sweeps.
pub fn step<Q: FloorQuery + ?Sized>(
    p: &WalkerParams,
    q: &Q,
    state: &mut WalkerState,
    input: &WalkerInput,
    tick: StepTick<'_>,
) -> Result<WalkerReport, WalkerError> {
    step_with_motion(p, q, &FloorMotion, state, input, tick)
}

/// One transactional tick with a host-supplied obstacle sweep and layered floors.
/// The obstacle hook runs once per tick, after integration and before floor/roof resolution. When
/// [`options`] puts the contact between the two kicks, the hook sees the velocity after the first kick.
pub fn step_with_motion<Q: FloorQuery + ?Sized, M: WalkerMotion + ?Sized>(
    p: &WalkerParams,
    q: &Q,
    motion: &M,
    state: &mut WalkerState,
    input: &WalkerInput,
    tick: StepTick<'_>,
) -> Result<WalkerReport, WalkerError> {
    let _fp = tick.mode.enter_step();
    let _span = tracing::trace_span!("character.step").entered();
    p.validate()?;
    if !tick.dt.is_finite() || tick.dt <= 0.0 || tick.dt > p.max_dt {
        return Err(WalkerError::BadDt);
    }
    if !input.movement.iter().all(|v| v.is_finite())
        || !(input.movement[0] * input.movement[0] + input.movement[1] * input.movement[1]).is_finite()
        || ![input.yaw_rate, input.turn, input.aim]
            .into_iter()
            .all(f32::is_finite)
        || !input.size.is_finite()
        || input.size < p.min_size
        || input.size > p.max_size
    {
        return Err(WalkerError::BadInput);
    }
    let o = &p.options;
    let condition = o.condition_factor(input.condition).ok_or(WalkerError::BadInput)?;
    let mut s = *state;
    if !finite(s.velocity) && o.non_finite_velocity == NonFiniteVelocityRule::Zero {
        s.velocity = Vec3::ZERO;
    }
    if !finite(s.position)
        || !finite(s.velocity)
        || !s.yaw.is_finite()
        || s.attitude.is_some_and(|a| !a.is_finite())
    {
        return Err(WalkerError::BadState);
    }
    let body = match o.rotation {
        RotationRule::YawAngle => None,
        RotationRule::Attitude { .. } => Some(
            s.attitude
                .unwrap_or_else(|| WalkerAttitude::level(s.yaw, tick.math))
                .orthonormal(tick.math)
                .ok_or(WalkerError::BadState)?,
        ),
    };
    let mut report = WalkerReport::default();
    let start = s.position;
    let xz = [start.x, start.z];
    let roof = q.ceiling_over(xz, start.y);
    if roof.is_some_and(|v| !v.is_finite()) {
        return Err(WalkerError::BadResult);
    }
    let requested = p.postures.get(input.posture);
    let requested_height = requested.height * input.size + requested.clearance;
    if roof.is_none_or(|r| start.y + requested_height <= r) {
        s.posture = input.posture
    } else {
        report.posture_blocked = true
    }
    let posture = p.postures.get(s.posture);
    let height = posture.height * input.size + posture.clearance;
    if !requested_height.is_finite() || !height.is_finite() {
        return Err(WalkerError::BadResult);
    }
    let initial = checked_floor(q, xz, start.y + p.floor_tolerance)?;
    let walkable = |f: &FloorSample| o.terrain.any_slope || f.normal[1] >= p.min_floor_normal_y;
    let supported = initial.is_some_and(|f| walkable(&f) && (start.y - f.y).abs() <= p.floor_tolerance);
    s.grounded &= supported;
    let normal = initial.map_or(Vec3::Y, |f| Vec3::new(f.normal[0], f.normal[1], f.normal[2]));
    let on_ground = s.grounded;
    let falling = !on_ground && s.velocity.y < 0.0;
    let own_set = if on_ground {
        o.ground
    } else if falling {
        o.falling
    } else {
        o.rising
    };
    let air = if on_ground || own_set.is_some() {
        1.0
    } else {
        p.air_control
    };
    let set = own_set
        .unwrap_or(ControlParams {
            forward_speed: p.max_speed,
            reverse_speed: p.max_speed,
            lateral_speed: p.max_speed,
            acceleration: p.acceleration,
            braking: p.braking,
            ..ControlParams::default()
        })
        .scaled(condition);
    let mut desired = match o.command {
        CommandFrame::World => world_velocity(p, input, s.posture, normal, set.forward_speed, tick.math),
        CommandFrame::Body => {
            let axes = body.unwrap_or_else(|| WalkerAttitude::level(s.yaw, tick.math));
            let axes = (axes.right, axes.front);
            body_velocity(p, input, s.posture, normal, &set, axes, tick.math)
        }
    };
    if on_ground && o.slope_command == SlopeCommand::Project {
        desired = desired - normal.scale(desired.dot(normal));
    }
    if !finite(desired) {
        return Err(WalkerError::BadResult);
    }
    let accel = if input.movement == [0.0; 2] {
        set.braking
    } else {
        set.acceleration
    };
    let cap = (accel * posture.acceleration_scale) * air;
    let begin = s.velocity;
    let mut force = Vec3::ZERO;
    match o.acceleration {
        AccelerationRule::VelocityChange => {
            let amount = cap * tick.dt;
            let dx = desired.x - begin.x;
            let dz = desired.z - begin.z;
            if !amount.is_finite()
                || (p.velocity_rule == VelocityRule::Radial
                    && amount != 0.0
                    && !(dx * dx + dz * dz).is_finite())
            {
                return Err(WalkerError::BadResult);
            }
            let change = limited_change(begin, desired, amount, p.velocity_rule, tick.math);
            if o.control_kick == ControlKick::Split {
                force = change.scale(1.0 / tick.dt);
            } else if p.velocity_rule == VelocityRule::Desired {
                s.velocity = Vec3::new(desired.x, begin.y, desired.z);
            } else {
                s.velocity = Vec3::new(begin.x + change.x, begin.y, begin.z + change.z);
            }
        }
        AccelerationRule::InverseStep => {
            let a = inverse_step_acceleration(begin, desired, on_ground, cap, p.velocity_rule, tick)?;
            if o.control_kick == ControlKick::Split {
                force = a;
            } else {
                s.velocity += a.scale(tick.dt);
            }
        }
    }
    let jump_speed = p.jump_speed * condition;
    if input.jump && on_ground && jump_speed > 0.0 {
        s.grounded = false;
        report.jumped = true
    }
    let was_grounded = s.grounded;
    let fall = if was_grounded && o.gravity == GravityRule::Unsupported {
        0.0
    } else {
        -p.gravity
    };
    force += Vec3::new(0.0, fall, 0.0);
    if falling {
        match o.fall_drag {
            FallDragRule::None => {}
            FallDragRule::Vertical { coefficient } => {
                force += Vec3::Y.scale((coefficient * begin.y) * begin.y);
            }
            FallDragRule::BodyUp { coefficient } => {
                let up = body.map_or(Vec3::Y, |b| b.up);
                let speed = DetMath::sqrt(tick.math, begin.dot(begin));
                force += up.scale((coefficient * speed) * det_max(-begin.dot(up), 0.0));
            }
        }
    }
    if report.jumped {
        let speed = jump_speed * size_scale(tick.math, input.size, p.jump_size_rule);
        match o.jump {
            JumpRule::SetVertical => s.velocity.y = speed,
            JumpRule::Impulse {
                normal_weight,
                up_weight,
            } => {
                let direction = normal.scale(normal_weight) + Vec3::Y.scale(up_weight);
                let direction = options::unit(direction, tick.math).ok_or(WalkerError::BadResult)?;
                force += direction.scale(speed / tick.dt);
            }
        }
    }
    // Without a horizontal acceleration the kicks touch only Y, which leaves the sign of a zero in X/Z.
    let vector_kicks = o.vector_kicks();
    let kick = |v: &mut Vec3, h: f32| {
        if vector_kicks {
            *v += force.scale(h);
        } else {
            v.y += fall * h;
        }
    };
    let first = tick.dt * p.split_fraction;
    let second = tick.dt * (1.0 - p.split_fraction);
    let late_kick = p.integration == IntegrationRule::KickDriftKick && o.contact_between_kicks();
    let mut pos = s.position;
    match p.integration {
        IntegrationRule::KickDriftKick => {
            kick(&mut s.velocity, first);
            pos += s.velocity.scale(tick.dt);
            if !late_kick {
                kick(&mut s.velocity, second);
            }
        }
        IntegrationRule::DriftKickDrift => {
            pos += s.velocity.scale(first);
            kick(&mut s.velocity, tick.dt);
            pos += s.velocity.scale(second);
        }
        IntegrationRule::SemiImplicit => {
            kick(&mut s.velocity, tick.dt);
            pos += s.velocity.scale(tick.dt);
        }
    }
    if !finite(pos) || !finite(s.velocity) {
        return Err(WalkerError::BadResult);
    }
    let mut movement = WalkerMove {
        start,
        position: pos,
        velocity: s.velocity,
        height,
        dt: tick.dt,
    };
    motion.constrain(&mut movement, tick)?;
    pos = movement.position;
    s.velocity = movement.velocity;
    if !finite(pos) || !finite(s.velocity) {
        return Err(WalkerError::BadResult);
    }
    match p.boundary {
        BoundaryRule::None => {}
        BoundaryRule::Clamp { min, max } => {
            let x = det_clamp(pos.x, min[0], max[0]);
            let z = det_clamp(pos.z, min[1], max[1]);
            if pos.x != x {
                s.velocity.x = 0.0
            }
            if pos.z != z {
                s.velocity.z = 0.0
            }
            pos.x = x;
            pos.z = z;
        }
        BoundaryRule::Wrap { min, max } => {
            pos.x = wrap(pos.x, min[0], max[0]);
            pos.z = wrap(pos.z, min[1], max[1]);
        }
    }
    let step_up = p.step_up * input.size;
    let far = [pos.x, pos.z];
    // The rise an unsupported character may land on within one tick.
    let reach = if o.terrain.any_step || o.contact != ContactRule::Level {
        det_max(p.floor_tolerance, step_up)
    } else {
        p.floor_tolerance
    };
    let floor = if !was_grounded {
        checked_floor(q, far, det_max(start.y, pos.y) + reach)?
    } else if o.terrain.any_step {
        checked_sample(q.nearest_floor(far, pos.y))?
    } else {
        checked_floor(q, far, start.y + step_up)?
    };
    s.floor = None;
    s.grounded = false;
    if let Some(f) = floor {
        let walkable = walkable(&f);
        let n = Vec3::new(f.normal[0], f.normal[1], f.normal[2]);
        let rise = f.y - start.y;
        let low_enough = o.terrain.any_step
            || if was_grounded {
                rise <= step_up
            } else {
                f.y <= start.y + reach
            };
        let in_snap = o.terrain.any_snap || rise >= -(p.snap_down * input.size);
        let impact = LandingImpact {
            speed: det_max(-s.velocity.dot(n), 0.0),
            normal: n,
        };
        let mut blocked = was_grounded && (!low_enough || !walkable);
        match o.contact {
            ContactRule::Level => {
                let following = was_grounded && in_snap;
                let crossed = !was_grounded && s.velocity.y <= 0.0 && pos.y <= f.y + p.floor_tolerance;
                if walkable && low_enough && (following || crossed) {
                    if !was_grounded {
                        report.landing = Some(impact);
                    }
                    pos.y = f.y;
                    s.velocity.y = 0.0;
                    s.grounded = true;
                    s.floor = Some(f);
                }
            }
            ContactRule::Normal { rest_speed } => {
                let touching = low_enough && pos.y <= f.y;
                let follows = o.terrain.any_snap || p.snap_down > 0.0;
                let following = was_grounded && follows && in_snap;
                if !blocked && (touching || following) {
                    pos.y = f.y;
                    let inward = s.velocity.dot(n);
                    if inward < 0.0 || !touching {
                        s.velocity -= n.scale(inward);
                    }
                    if !was_grounded && !report.jumped && walkable && inward < 0.0 {
                        report.landing = Some(impact);
                    }
                    let rests = !touching || s.velocity.dot(n) < rest_speed;
                    if walkable && !report.jumped && rests {
                        s.grounded = true;
                        s.floor = Some(f);
                    }
                }
            }
        }
        blocked &= !s.grounded;
        if blocked {
            pos = start;
            s.velocity.x = 0.0;
            s.velocity.z = 0.0;
            if late_kick || vector_kicks || o.contact != ContactRule::Level {
                s.velocity.y = 0.0;
            }
            s.floor = initial;
            s.grounded = supported;
            report.blocked = true;
        }
    }
    if late_kick && !report.blocked {
        kick(&mut s.velocity, second);
    }
    let roof = q.ceiling_over([pos.x, pos.z], start.y);
    if let Some(roof) = roof {
        if !roof.is_finite() {
            return Err(WalkerError::BadResult);
        }
        if pos.y + height > roof && pos.y >= start.y {
            pos.y = roof - height;
            s.velocity.y = det_min(s.velocity.y, 0.0);
            report.ceiling_hit = true;
            if pos.y < start.y && was_grounded {
                return Err(WalkerError::BadResult);
            }
        }
    }
    s.position = pos;
    match (o.rotation, body) {
        (
            RotationRule::Attitude {
                max_rate,
                tilt_up_weight,
            },
            Some(body),
        ) => {
            let ([lateral, forward], _) = limited_command(p, input, tick.math);
            let reference = if on_ground {
                options::unit(normal + Vec3::Y.scale(tilt_up_weight), tick.math)
                    .ok_or(WalkerError::BadResult)?
            } else {
                Vec3::Y
            };
            let steering = options::Steering {
                lateral,
                forward,
                turn: input.turn,
                aim: input.aim,
                reference,
                max_rate,
                dt: tick.dt,
            };
            let turned = options::steer(body, &set, steering, tick.math).ok_or(WalkerError::BadResult)?;
            s.yaw = DetMath::atan2(tick.math, turned.front.x, turned.front.z);
            s.attitude = Some(turned);
        }
        _ => {
            s.yaw += input.yaw_rate * tick.dt;
            s.attitude = None;
        }
    }
    s.yaw = match p.yaw_rule {
        YawRule::Unbounded => s.yaw,
        YawRule::Clamp { min, max } => det_clamp(s.yaw, min, max),
        YawRule::Wrap { min, max } => wrap(s.yaw, min, max),
    };
    if !finite(s.position)
        || !finite(s.velocity)
        || !s.yaw.is_finite()
        || s.attitude.is_some_and(|a| !a.is_finite())
        || report.landing.is_some_and(|impact| !impact.speed.is_finite())
    {
        return Err(WalkerError::BadResult);
    }
    *state = s;
    Ok(report)
}

impl DetState for WalkerState {
    const STATE_TAG: [u8; 8] = *b"charwalk";
    const STATE_VERSION: u32 = 2;
    fn save(&self, w: &mut DetWriter) {
        self.position.save(w);
        self.velocity.save(w);
        w.f32(self.yaw);
        w.put(&self.posture);
        w.bool(self.grounded);
        w.bool(self.floor.is_some());
        if let Some(f) = self.floor {
            f.save(w)
        }
        w.bool(self.attitude.is_some());
        if let Some(a) = self.attitude {
            a.save(w)
        }
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            position: Vec3::load(r)?,
            velocity: Vec3::load(r)?,
            yaw: r.f32()?,
            posture: r.take()?,
            grounded: r.bool()?,
            floor: if r.bool()? {
                Some(FloorSample::load(r)?)
            } else {
                None
            },
            attitude: if r.bool()? {
                Some(WalkerAttitude::load(r)?)
            } else {
                None
            },
        })
    }
}
impl StateHash for WalkerState {
    fn hash_into(&self, m: &mut Mix) {
        self.position.hash_into(m);
        self.velocity.hash_into(m);
        m.f32(self.yaw);
        m.u64(self.posture as u64);
        self.grounded.hash_into(m);
        self.floor.hash_into(m);
        // An absent orientation adds nothing, so states without one keep their hashes.
        if let Some(a) = self.attitude {
            a.hash_into(m);
        }
    }
}
impl DetState for WalkerParams {
    const STATE_TAG: [u8; 8] = *b"charparm";
    const STATE_VERSION: u32 = 2;
    fn save(&self, w: &mut DetWriter) {
        w.put(self)
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let p: Self = r.take()?;
        p.validate().map_err(DetStateError::bad_value)?;
        Ok(p)
    }
}
impl StateHash for WalkerParams {
    fn hash_into(&self, m: &mut Mix) {
        let Self {
            max_speed,
            acceleration,
            braking,
            air_control,
            gravity,
            jump_speed,
            step_up,
            snap_down,
            min_floor_normal_y,
            floor_tolerance,
            input_limit,
            min_size,
            max_size,
            max_dt,
            split_fraction,
            integration,
            velocity_rule,
            size_rule,
            jump_size_rule,
            slope_rule,
            postures,
            boundary,
            yaw_rule,
            options,
        } = self;
        for scalar in [
            max_speed,
            acceleration,
            braking,
            air_control,
            gravity,
            jump_speed,
            step_up,
            snap_down,
            min_floor_normal_y,
            floor_tolerance,
            input_limit,
            min_size,
            max_size,
            max_dt,
            split_fraction,
        ] {
            m.fold(scalar);
        }
        m.fold(integration);
        m.fold(velocity_rule);
        m.fold(size_rule);
        m.fold(jump_size_rule);
        m.fold(slope_rule);
        m.fold(postures);
        m.fold(boundary);
        m.fold(yaw_rule);
        // Default options add nothing, so settings without options keep their hashes.
        if *options != WalkerOptions::default() {
            m.fold(options);
        }
    }
}
impl DetState for WalkerInput {
    const STATE_TAG: [u8; 8] = *b"charinpt";
    const STATE_VERSION: u32 = 2;
    fn save(&self, w: &mut DetWriter) {
        w.put(self)
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        r.take()
    }
}
impl StateHash for WalkerInput {
    fn hash_into(&self, m: &mut Mix) {
        let Self {
            movement,
            posture,
            size,
            jump,
            yaw_rate,
            condition,
            turn,
            aim,
        } = self;
        m.fold(movement);
        m.fold(posture);
        m.fold(size);
        m.fold(jump);
        m.fold(yaw_rate);
        // Neutral values add nothing, so commands without them keep their hashes.
        if [*condition, *turn, *aim] != [1.0, 0.0, 0.0] {
            m.fold(&[*condition, *turn, *aim]);
        }
    }
}

macro_rules! saved_settings {
    ($($ty:ty => $tag:expr),* $(,)?) => {$(
        impl DetState for $ty {
            const STATE_TAG: [u8; 8] = *$tag;
            const STATE_VERSION: u32 = 1;
            fn save(&self, w: &mut DetWriter) { w.put(self); }
            fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> { r.take() }
        }
        impl StateHash for $ty {
            fn hash_into(&self, m: &mut Mix) { m.fold(self); }
        }
    )*};
}
saved_settings! {
    Posture => b"charpost",
    PostureParams => b"charppar",
    Postures => b"charpsts",
    IntegrationRule => b"charinte",
    SizeRule => b"charsize",
    SlopeRule => b"charslop",
    VelocityRule => b"charvelr",
    BoundaryRule => b"charbndr",
    YawRule => b"charyawr",
    WalkerOptions => b"charopts",
    ControlParams => b"charctrl",
}

impl DetState for LandingImpact {
    const STATE_TAG: [u8; 8] = *b"charland";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        w.f32(self.speed);
        self.normal.save(w);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            speed: r.f32()?,
            normal: Vec3::load(r)?,
        })
    }
}
impl StateHash for LandingImpact {
    fn hash_into(&self, m: &mut Mix) {
        self.speed.hash_into(m);
        self.normal.hash_into(m);
    }
}
