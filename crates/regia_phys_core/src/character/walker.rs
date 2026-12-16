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

use super::{CharacterPolicy, StepTick};
use crate::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::query::floor::{FloorKind, FloorQuery, FloorSample};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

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
        }
    }
}

/// One tick's command; movement is in world X/Z and yaw does not rotate it.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WalkerInput {
    /// Desired horizontal direction; its length preserves analog input up to `input_limit`.
    pub movement: [f32; 2],
    /// Requested posture, subject to clearance.
    pub posture: Posture,
    /// Positive dimensionless body size.
    pub size: f32,
    /// Jump edge; only a grounded character can jump.
    pub jump: bool,
    /// Signed yaw velocity in radians per second.
    pub yaw_rate: f32,
}
impl Default for WalkerInput {
    fn default() -> Self {
        Self {
            movement: [0.0; 2],
            posture: Posture::Standing,
            size: 1.0,
            jump: false,
            yaw_rate: 0.0,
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
    /// First contact after free fall or jumping; not emitted on ordinary floor following.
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
        Ok(())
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

/// Desired velocity before acceleration, using the speed and scaling equations in the module docs.
///
/// `normal` must be an upward unit normal and inputs must already satisfy [`WalkerParams::validate`]
/// and finite command checks. The returned Y component is zero.
#[must_use]
pub fn desired_velocity(
    p: &WalkerParams,
    input: &WalkerInput,
    posture: Posture,
    normal: Vec3,
    math: &dyn DetMath,
) -> Vec3 {
    let len = length2(math, input.movement[0], input.movement[1]);
    let k = if len > p.input_limit {
        p.input_limit / len
    } else {
        1.0
    };
    let x = input.movement[0] * k;
    let z = input.movement[1] * k;
    let slope = match p.slope_rule {
        SlopeRule::None => 1.0,
        SlopeRule::NormalY => normal.y,
        SlopeRule::Directional {
            offset,
            factor,
            min,
            max,
        } => {
            let (dx, dz) = if len > 0.0 {
                (input.movement[0] / len, input.movement[1] / len)
            } else {
                (0.0, 0.0)
            };
            det_clamp(offset + factor * (dx * normal.x + dz * normal.z), min, max)
        }
    };
    let speed = ((p.max_speed * p.postures.get(posture).speed_scale)
        * size_scale(math, input.size, p.size_rule))
        * slope;
    Vec3::new(x * speed, 0.0, z * speed)
}

/// Limit a horizontal velocity's length to `cap`, preserving Y; `cap` must be finite and nonnegative.
/// The ratio is computed first, then multiplied into X/Z independently.
/// The horizontal squared length must be finite; the checked step rejects larger values.
#[must_use]
pub fn capped_velocity(v: Vec3, cap: f32, math: &dyn DetMath) -> Vec3 {
    let len = length2(math, v.x, v.z);
    if len > cap {
        let k = cap / len;
        Vec3::new(v.x * k, v.y, v.z * k)
    } else {
        v
    }
}

fn approach(v: Vec3, target: Vec3, amount: f32, rule: VelocityRule, math: &dyn DetMath) -> Vec3 {
    if rule == VelocityRule::Desired {
        return Vec3::new(target.x, v.y, target.z);
    }
    let delta = target - Vec3::new(v.x, 0.0, v.z);
    let d = if rule == VelocityRule::PerAxis {
        Vec3::new(
            det_clamp(delta.x, -amount, amount),
            0.0,
            det_clamp(delta.z, -amount, amount),
        )
    } else {
        capped_velocity(delta, amount, math)
    };
    Vec3::new(v.x + d.x, v.y, v.z + d.z)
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
    let floor = q.floor_under(xz, y);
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
/// The obstacle hook runs once per tick, after integration and before floor/roof resolution.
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
        || !input.yaw_rate.is_finite()
        || !input.size.is_finite()
        || input.size < p.min_size
        || input.size > p.max_size
    {
        return Err(WalkerError::BadInput);
    }
    if !finite(state.position) || !finite(state.velocity) || !state.yaw.is_finite() {
        return Err(WalkerError::BadState);
    }
    let mut s = *state;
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
    let supported = initial
        .is_some_and(|f| f.normal[1] >= p.min_floor_normal_y && (start.y - f.y).abs() <= p.floor_tolerance);
    s.grounded &= supported;
    let normal = initial.map_or(Vec3::Y, |f| Vec3::new(f.normal[0], f.normal[1], f.normal[2]));
    let desired = desired_velocity(p, input, s.posture, normal, tick.math);
    let accel = if input.movement == [0.0; 2] {
        p.braking
    } else {
        p.acceleration
    };
    let amount =
        ((accel * posture.acceleration_scale) * if s.grounded { 1.0 } else { p.air_control }) * tick.dt;
    let dx = desired.x - s.velocity.x;
    let dz = desired.z - s.velocity.z;
    if !finite(desired)
        || !amount.is_finite()
        || (p.velocity_rule == VelocityRule::Radial && !(dx * dx + dz * dz).is_finite())
    {
        return Err(WalkerError::BadResult);
    }
    s.velocity = approach(s.velocity, desired, amount, p.velocity_rule, tick.math);
    if input.jump && s.grounded && p.jump_speed > 0.0 {
        s.velocity.y = p.jump_speed * size_scale(tick.math, input.size, p.jump_size_rule);
        s.grounded = false;
        report.jumped = true
    }
    let was_grounded = s.grounded;
    let a = if s.grounded { 0.0 } else { -p.gravity };
    let first = tick.dt * p.split_fraction;
    let second = tick.dt * (1.0 - p.split_fraction);
    let mut pos = s.position;
    match p.integration {
        IntegrationRule::KickDriftKick => {
            s.velocity.y += a * first;
            pos += s.velocity.scale(tick.dt);
            s.velocity.y += a * second;
        }
        IntegrationRule::DriftKickDrift => {
            pos += s.velocity.scale(first);
            s.velocity.y += a * tick.dt;
            pos += s.velocity.scale(second);
        }
        IntegrationRule::SemiImplicit => {
            s.velocity.y += a * tick.dt;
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
    let query_y = if was_grounded {
        start.y + p.step_up * input.size
    } else {
        det_max(start.y, pos.y) + p.floor_tolerance
    };
    let floor = checked_floor(q, [pos.x, pos.z], query_y)?;
    s.floor = None;
    s.grounded = false;
    if let Some(f) = floor {
        let walkable = f.normal[1] >= p.min_floor_normal_y;
        let rise = f.y - start.y;
        let following =
            was_grounded && walkable && rise <= p.step_up * input.size && rise >= -(p.snap_down * input.size);
        let crossed = !was_grounded
            && s.velocity.y <= 0.0
            && f.y <= start.y + p.floor_tolerance
            && pos.y <= f.y + p.floor_tolerance;
        if walkable && (following || crossed) {
            if !was_grounded {
                let n = Vec3::new(f.normal[0], f.normal[1], f.normal[2]);
                report.landing = Some(LandingImpact {
                    speed: det_max(-s.velocity.dot(n), 0.0),
                    normal: n,
                });
            }
            pos.y = f.y;
            s.velocity.y = 0.0;
            s.grounded = true;
            s.floor = Some(f);
        } else if was_grounded && (rise > p.step_up * input.size || !walkable) {
            pos.x = start.x;
            pos.z = start.z;
            pos.y = start.y;
            s.velocity.x = 0.0;
            s.velocity.z = 0.0;
            s.floor = initial;
            s.grounded = supported;
            report.blocked = true;
        }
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
    s.yaw += input.yaw_rate * tick.dt;
    s.yaw = match p.yaw_rule {
        YawRule::Unbounded => s.yaw,
        YawRule::Clamp { min, max } => det_clamp(s.yaw, min, max),
        YawRule::Wrap { min, max } => wrap(s.yaw, min, max),
    };
    if !finite(s.position)
        || !finite(s.velocity)
        || !s.yaw.is_finite()
        || report.landing.is_some_and(|impact| !impact.speed.is_finite())
    {
        return Err(WalkerError::BadResult);
    }
    *state = s;
    Ok(report)
}

impl DetState for WalkerState {
    const STATE_TAG: [u8; 8] = *b"charwalk";
    const STATE_VERSION: u32 = 1;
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
    }
}
impl DetState for WalkerParams {
    const STATE_TAG: [u8; 8] = *b"charparm";
    const STATE_VERSION: u32 = 1;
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
        m.fold(self);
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
    WalkerInput => b"charinpt",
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
