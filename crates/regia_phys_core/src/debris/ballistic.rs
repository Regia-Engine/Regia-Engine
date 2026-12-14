// SPDX-License-Identifier: MPL-2.0
//! Ballistic debris tier: parameterized closed-form flight/bounce/rest and the single generic
//! stepped integrator over [`PoseScalar`] (`F32` and `Fixed`) with [`ChunkCollide::GroundClampOnly`]
//! (ADR-14320).
//!
//! Every constant, threshold and bounce rule is a caller parameter. Regia's defaults in
//! [`BallisticParams::REGIA`] are engine-neutral; games pass their own numbers or plug a
//! [`BounceHook`] into [`BounceRule::Custom`] while staying inside the Strict `DetMath` rules.
//!
//! Standalone analytical/stepped helpers require round-to-nearest and gradual underflow on
//! entry. A DetMath provider does not configure the calling thread. Callbacks must preserve
//! those controls and deterministic operation order; Strict/Fast equality has that precondition.
//! The checked, mode-selecting burst API is `super::replay::tick_replay_at_mode`.
//!
//! ## Exact operation order
//!
//! ### Velocity step ([`step_ballistic_velocity`])
//!
//! Given `vel = [vx, vy, vz]` (m/s), positive downward `gravity` (m/s²), `air_density` (kg/m³),
//! `drag: QuadraticDragParams` and `dt > 0`:
//!
//! ```text
//! vy   = vy - gravity * dt
//! speed = sqrt(vx*vx + vy*vy + vz*vz)        // IEEE sqrt, skipped if air_density <= 0
//! if speed is not less than drag.min_speed (including unordered comparisons):
//!     drop = det_min(drag.drag_per_m * (air_density / drag.ref_air) * speed * dt, 1.0)
//!     keep = 1.0 - drop
//!     vel  = [vx * keep, vy * keep, vz * keep]
//! ```
//!
//! ### Closed-form flight ([`eval_closed_form`])
//!
//! For each parabolic arc starting at `(p0, v0, rot0, w0)` with remaining time `rem >= 0`,
//! gravity `g > 0`, and rest surface height `rest_y = floor_y + half_height`:
//!
//! ```text
//! disc  = v0.y * v0.y + 2.0 * g * (p0.y - rest_y)
//! t_hit = 0.0                                 if p0.y <= rest_y && v0.y <= 0.0
//!       = (v0.y + sqrt(disc)) / g             if disc >= 0.0
//!       = +inf                                otherwise
//! ```
//!
//! While `rem < t_hit`, position and velocity follow:
//!
//! ```text
//! drag_scale = exp(-linear_drag * rem)        if linear_drag > 0.0 else 1.0
//! pos = [p0.x + v0.x * rem * drag_scale,
//!        p0.y + v0.y * rem - 0.5 * g * rem * rem,
//!        p0.z + v0.z * rem * drag_scale]
//! vel = [v0.x * drag_scale, v0.y - g * rem, v0.z * drag_scale]
//! rot = rot0 + w0 * rem
//! ```
//!
//! At each impact (`rem >= t_hit`), `BounceRule::ElasticRest` evaluates in order:
//!
//! ```text
//! rebound_y = -impact_vy * restitution
//! if rebound_y < rest_speed:
//!     resting = true; vel = [0, 0, 0]; ang_vel = [0, 0, 0]
//! else:
//!     vel     = [vx * tangential_damping, rebound_y, vz * tangential_damping]
//!     ang_vel = [wx * angular_damping, wy * angular_damping, wz * angular_damping]
//! ```

use std::fmt;

use crate::det_math::DetMath;
use crate::float::{det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::sqrt;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::quantize::{from_grid, round_to_grid};

/// Fixed-point Q10 shift (`1024 = 1 mm/tick`).
pub const Q10_SHIFT: i32 = 10;
/// Fixed-point Q10 scale (`1 << 10 = 1024`).
pub const Q10_ONE: i32 = 1 << Q10_SHIFT;

/// Collision mode for debris chunks behind the unified API.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ChunkCollide {
    /// Stepped ballistic tier: integrates motion and clamps/bounces against the floor height only.
    GroundClampOnly,
    /// Rigid tier: dynamic body in the Soft Step [`crate::world::World`] colliding with static
    /// geometry, other bodies and other chunks.
    #[default]
    Full,
}

impl ChunkCollide {
    pub(crate) fn tag(self) -> u32 {
        match self {
            Self::GroundClampOnly => 0,
            Self::Full => 1,
        }
    }
}

impl StateHash for ChunkCollide {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.tag()));
    }
}

/// Scalar representation for the stepped ballistic tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PoseScalarKind {
    /// Strict IEEE `f32` meters, radians, m/s and rad/s.
    #[default]
    F32,
    /// Integer fixed-point: millimeters, milliradians, Q10 velocity per tick, gravity rounded
    /// once per step.
    Fixed,
}

impl PoseScalarKind {
    pub(crate) fn tag(self) -> u32 {
        match self {
            Self::F32 => 0,
            Self::Fixed => 1,
        }
    }
}

impl StateHash for PoseScalarKind {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.tag()));
    }
}

pub use super::floor::{DebrisFloor, FlatFloor, TerrainFloor};

/// Quadratic atmospheric drag parameters for [`step_ballistic_velocity`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuadraticDragParams {
    /// Quadratic drag coefficient (1/m) at `ref_air`.
    pub drag_per_m: f32,
    /// Reference air density (kg/m³).
    pub ref_air: f32,
    /// Speeds strictly below this threshold (m/s) skip drag.
    pub min_speed: f32,
}

impl QuadraticDragParams {
    /// Regia's neutral drag defaults (`0.002 / m` at `1.2 kg/m³`, `1e-6 m/s` cutoff).
    pub const REGIA: Self = Self {
        drag_per_m: 0.002,
        ref_air: 1.2,
        min_speed: 1.0e-6,
    };

    /// Zero drag (vacuum).
    pub const ZERO: Self = Self {
        drag_per_m: 0.0,
        ref_air: 1.0,
        min_speed: 1.0e-6,
    };
}

impl Default for QuadraticDragParams {
    fn default() -> Self {
        Self::REGIA
    }
}

/// Semi-implicit ballistic velocity step under downward `gravity` (m/s²) and quadratic air drag.
///
/// Exact operation order is documented in the module rustdoc. `regia_detsim::ballistic::step_debris`
/// calls this with its parameter set so every existing lockstep golden keeps its exact bits.
#[must_use]
pub fn step_ballistic_velocity(
    mut vel: [f32; 3],
    gravity: f32,
    air_density: f32,
    drag: QuadraticDragParams,
    dt: f32,
) -> [f32; 3] {
    if !(dt.is_finite() && dt > 0.0) {
        return vel;
    }
    vel[1] -= gravity * dt;
    if air_density.is_finite()
        && air_density > 0.0
        && drag.drag_per_m.is_finite()
        && drag.drag_per_m > 0.0
        && drag.ref_air.is_finite()
        && drag.ref_air > 0.0
    {
        let speed = sqrt(vel[0] * vel[0] + vel[1] * vel[1] + vel[2] * vel[2]);
        if speed < drag.min_speed {
            return vel;
        }
        let drop = det_min(drag.drag_per_m * (air_density / drag.ref_air) * speed * dt, 1.0);
        let keep = 1.0 - drop;
        vel[0] *= keep;
        vel[1] *= keep;
        vel[2] *= keep;
    }
    vel
}

/// Inputs passed to a custom [`BounceHook`] when a ballistic chunk hits the floor.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BounceContext {
    /// Impact position (meters).
    pub position: [f32; 3],
    /// Incoming linear velocity at impact (m/s; `velocity[1] <= 0`).
    pub velocity: [f32; 3],
    /// Incoming angular velocity (rad/s).
    pub angular_velocity: [f32; 3],
    /// Supporting surface height under the chunk (meters).
    pub floor_y: f32,
    /// Bounce number (1 on the first impact).
    pub bounce_index: u8,
    /// Restitution parameter from [`BallisticParams`].
    pub restitution: f32,
    /// Tangential damping parameter from [`BallisticParams`].
    pub tangential_damping: f32,
    /// Angular damping parameter from [`BallisticParams`].
    pub angular_damping: f32,
    /// Rest-speed threshold from [`BallisticParams`].
    pub rest_speed: f32,
}

/// Post-impact state returned by a [`BounceHook`] or built-in [`BounceRule`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BounceResult {
    /// Post-bounce linear velocity (m/s).
    pub velocity: [f32; 3],
    /// Post-bounce angular velocity (rad/s).
    pub angular_velocity: [f32; 3],
    /// When `true`, the chunk comes to rest on the floor.
    pub resting: bool,
}

/// Escape-hatch callback for games whose bounce law cannot be expressed by [`BounceRule`]
/// parameters alone. Implementations must stay inside the Strict `DetMath` rules.
pub type BounceHook = fn(BounceContext) -> BounceResult;

/// Ground-bounce response rule for the ballistic tier.
#[derive(Clone, Copy)]
pub enum BounceRule {
    /// Reflect normal velocity by `restitution`, damp tangential and angular velocity, and rest
    /// once upward rebound speed falls below `rest_speed`.
    ElasticRest,
    /// Stop and rest immediately on the first contact with the floor (`GroundClampOnly` stick).
    StopOnFirstHit,
    /// Zero downward velocity without bouncing; keep sliding horizontally damped until speed drops
    /// below `rest_speed`.
    NoBounce,
    /// Game-supplied pure bounce law (escape hatch).
    Custom(BounceHook),
}

impl fmt::Debug for BounceRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ElasticRest => f.write_str("BounceRule::ElasticRest"),
            Self::StopOnFirstHit => f.write_str("BounceRule::StopOnFirstHit"),
            Self::NoBounce => f.write_str("BounceRule::NoBounce"),
            Self::Custom(_) => f.write_str("BounceRule::Custom(<fn>)"),
        }
    }
}

impl PartialEq for BounceRule {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::ElasticRest, Self::ElasticRest)
            | (Self::StopOnFirstHit, Self::StopOnFirstHit)
            | (Self::NoBounce, Self::NoBounce) => true,
            (Self::Custom(a), Self::Custom(b)) => core::ptr::fn_addr_eq(*a, *b),
            _ => false,
        }
    }
}

impl Eq for BounceRule {}

impl BounceRule {
    /// Evaluate the bounce rule for `ctx` in documented operation order.
    #[must_use]
    pub fn resolve(self, ctx: BounceContext) -> BounceResult {
        match self {
            Self::ElasticRest => {
                let rebound_y = -ctx.velocity[1] * ctx.restitution;
                if rebound_y < ctx.rest_speed {
                    BounceResult {
                        velocity: [0.0, 0.0, 0.0],
                        angular_velocity: [0.0, 0.0, 0.0],
                        resting: true,
                    }
                } else {
                    BounceResult {
                        velocity: [
                            ctx.velocity[0] * ctx.tangential_damping,
                            rebound_y,
                            ctx.velocity[2] * ctx.tangential_damping,
                        ],
                        angular_velocity: [
                            ctx.angular_velocity[0] * ctx.angular_damping,
                            ctx.angular_velocity[1] * ctx.angular_damping,
                            ctx.angular_velocity[2] * ctx.angular_damping,
                        ],
                        resting: false,
                    }
                }
            }
            Self::StopOnFirstHit => BounceResult {
                velocity: [0.0, 0.0, 0.0],
                angular_velocity: [0.0, 0.0, 0.0],
                resting: true,
            },
            Self::NoBounce => {
                let vx = ctx.velocity[0] * ctx.tangential_damping;
                let vz = ctx.velocity[2] * ctx.tangential_damping;
                let horiz_sq = vx * vx + vz * vz;
                if horiz_sq < ctx.rest_speed * ctx.rest_speed {
                    BounceResult {
                        velocity: [0.0, 0.0, 0.0],
                        angular_velocity: [0.0, 0.0, 0.0],
                        resting: true,
                    }
                } else {
                    BounceResult {
                        velocity: [vx, 0.0, vz],
                        angular_velocity: [
                            ctx.angular_velocity[0] * ctx.angular_damping,
                            ctx.angular_velocity[1] * ctx.angular_damping,
                            ctx.angular_velocity[2] * ctx.angular_damping,
                        ],
                        resting: false,
                    }
                }
            }
            Self::Custom(hook) => hook(ctx),
        }
    }

    pub(crate) fn tag(self) -> u32 {
        match self {
            Self::ElasticRest => 0,
            Self::StopOnFirstHit => 1,
            Self::NoBounce => 2,
            Self::Custom(_) => 3,
        }
    }

    pub(crate) fn from_tag(tag: u32) -> Result<Self, DetStateError> {
        match tag {
            0 => Ok(Self::ElasticRest),
            1 => Ok(Self::StopOnFirstHit),
            2 => Ok(Self::NoBounce),
            3 => Err(DetStateError::bad_value(
                "BounceRule::Custom cannot be deserialized without re-binding the hook",
            )),
            v => Err(DetStateError::bad_value(format_args!("BounceRule tag {v}"))),
        }
    }
}

impl StateHash for BounceRule {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.tag()));
    }
}

/// Parameterized family configuration for the ballistic debris tier (closed-form and stepped).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BallisticParams {
    /// Positive downward gravity magnitude (m/s²).
    pub gravity: f32,
    /// Normal coefficient of restitution (`0..=1`).
    pub restitution: f32,
    /// Horizontal velocity retention factor applied at each floor impact (`0..=1`).
    pub tangential_damping: f32,
    /// Angular velocity retention factor applied at each floor impact (`0..=1`).
    pub angular_damping: f32,
    /// Rebound speed threshold (m/s) below which a chunk comes to rest.
    pub rest_speed: f32,
    /// Exponential horizontal drag rate (1/s) for closed-form flight (`0` disables drag).
    pub linear_drag: f32,
    /// Air density (kg/m³) for stepped quadratic drag (`0` = vacuum).
    pub air_density: f32,
    /// Quadratic drag parameters for the stepped member.
    pub quadratic_drag: QuadraticDragParams,
    /// Maximum bounce count before forcing rest.
    pub max_bounces: u8,
    /// Lifetime in seconds (`<= 0` or non-finite means infinite).
    pub lifetime: f32,
    /// Floor impact response rule.
    pub bounce_rule: BounceRule,
}

impl BallisticParams {
    /// Regia's engine-neutral defaults.
    pub const REGIA: Self = Self {
        gravity: 9.81,
        restitution: 0.35,
        tangential_damping: 0.65,
        angular_damping: 0.5,
        rest_speed: 0.4,
        linear_drag: 0.0,
        air_density: 0.0,
        quadratic_drag: QuadraticDragParams::REGIA,
        max_bounces: 6,
        lifetime: 12.0,
        bounce_rule: BounceRule::ElasticRest,
    };

    pub(crate) fn save(&self, w: &mut DetWriter) {
        w.f32(self.gravity);
        w.f32(self.restitution);
        w.f32(self.tangential_damping);
        w.f32(self.angular_damping);
        w.f32(self.rest_speed);
        w.f32(self.linear_drag);
        w.f32(self.air_density);
        w.f32(self.quadratic_drag.drag_per_m);
        w.f32(self.quadratic_drag.ref_air);
        w.f32(self.quadratic_drag.min_speed);
        w.u8(self.max_bounces);
        w.f32(self.lifetime);
        w.u32(self.bounce_rule.tag());
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            gravity: r.f32()?,
            restitution: r.f32()?,
            tangential_damping: r.f32()?,
            angular_damping: r.f32()?,
            rest_speed: r.f32()?,
            linear_drag: r.f32()?,
            air_density: r.f32()?,
            quadratic_drag: QuadraticDragParams {
                drag_per_m: r.f32()?,
                ref_air: r.f32()?,
                min_speed: r.f32()?,
            },
            max_bounces: r.u8()?,
            lifetime: r.f32()?,
            bounce_rule: BounceRule::from_tag(r.u32()?)?,
        })
    }
}

impl Default for BallisticParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for BallisticParams {
    fn hash_into(&self, mix: &mut Mix) {
        mix.f32(self.gravity);
        mix.f32(self.restitution);
        mix.f32(self.tangential_damping);
        mix.f32(self.angular_damping);
        mix.f32(self.rest_speed);
        mix.f32(self.linear_drag);
        mix.f32(self.air_density);
        mix.f32(self.quadratic_drag.drag_per_m);
        mix.f32(self.quadratic_drag.ref_air);
        mix.f32(self.quadratic_drag.min_speed);
        mix.u64(u64::from(self.max_bounces));
        mix.f32(self.lifetime);
        self.bounce_rule.hash_into(mix);
    }
}

/// Spawn draws for one closed-form ballistic debris chunk.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClosedFormChunk {
    /// Initial world position at `t = 0` (meters).
    pub origin: [f32; 3],
    /// Initial linear velocity at `t = 0` (m/s).
    pub velocity: [f32; 3],
    /// Initial orientation angles `[rx, ry, rz]` at `t = 0` (rad).
    pub orientation: [f32; 3],
    /// Initial angular velocity `[wx, wy, wz]` at `t = 0` (rad/s).
    pub angular_velocity: [f32; 3],
    /// Vertical half-extent above the floor at rest (meters).
    pub half_height: f32,
    /// Deterministic seed tag carried from the spawn draw.
    pub seed: u64,
}

impl StateHash for ClosedFormChunk {
    fn hash_into(&self, mix: &mut Mix) {
        self.origin.hash_into(mix);
        self.velocity.hash_into(mix);
        self.orientation.hash_into(mix);
        self.angular_velocity.hash_into(mix);
        mix.f32(self.half_height);
        mix.u64(self.seed);
    }
}

impl DetState for ClosedFormChunk {
    const STATE_TAG: [u8; 8] = *b"debclose";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        for v in self.origin {
            w.f32(v);
        }
        for v in self.velocity {
            w.f32(v);
        }
        for v in self.orientation {
            w.f32(v);
        }
        for v in self.angular_velocity {
            w.f32(v);
        }
        w.f32(self.half_height);
        w.u64(self.seed);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            origin: [r.f32()?, r.f32()?, r.f32()?],
            velocity: [r.f32()?, r.f32()?, r.f32()?],
            orientation: [r.f32()?, r.f32()?, r.f32()?],
            angular_velocity: [r.f32()?, r.f32()?, r.f32()?],
            half_height: r.f32()?,
            seed: r.u64()?,
        })
    }
}

/// Evaluated closed-form ballistic chunk state at elapsed time `t`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClosedFormSample {
    /// World position (meters).
    pub position: [f32; 3],
    /// Orientation angles `[rx, ry, rz]` (rad).
    pub orientation: [f32; 3],
    /// Linear velocity (m/s).
    pub velocity: [f32; 3],
    /// Angular velocity (rad/s).
    pub angular_velocity: [f32; 3],
    /// Number of floor impacts completed at or before `t`.
    pub bounces: u8,
    /// Whether the chunk has come to rest on the floor.
    pub resting: bool,
    /// Whether `t` is still within [`BallisticParams::lifetime`].
    pub alive: bool,
}

/// Evaluate a [`ClosedFormChunk`] as a pure function of elapsed time `t` (seconds since spawn).
///
/// With zero gravity, an incoming linear arc hits after `(rest_y - p.y) / v.y`.
/// A non-rebounding response (`velocity.y <= 0`) slides on the impact plane for the remaining
/// time without further impacts: `x = hit_x + vx * rem * exp(-linear_drag * rem)` (likewise Z),
/// `y = rest_y`, and horizontal velocity is multiplied by the same exponential. The returned
/// sample rests when that speed is below `rest_speed`. This analytical member assumes a
/// horizontal supporting plane for each arc; use the stepped member for varying floor heights.
/// If finite initial state overflows during evaluation, return that initial state with zero
/// completed impacts. This keeps a failed numerical advance from entering stored state.
/// Standalone callers and hooks preserve round-to-nearest and gradual underflow.
#[must_use]
pub fn eval_closed_form<M: DetMath>(
    chunk: &ClosedFormChunk,
    t: f32,
    params: &BallisticParams,
    floor: &dyn DebrisFloor,
    math: &M,
) -> ClosedFormSample {
    let sample = eval_closed_form_inner(chunk, t, params, floor, math);
    if sample.position.iter().all(|value| value.is_finite())
        && sample.orientation.iter().all(|value| value.is_finite())
        && sample.velocity.iter().all(|value| value.is_finite())
        && sample.angular_velocity.iter().all(|value| value.is_finite())
    {
        sample
    } else {
        initial_closed_form_sample(chunk, sample.alive)
    }
}

fn initial_closed_form_sample(chunk: &ClosedFormChunk, alive: bool) -> ClosedFormSample {
    ClosedFormSample {
        position: chunk.origin,
        orientation: chunk.orientation,
        velocity: chunk.velocity,
        angular_velocity: chunk.angular_velocity,
        bounces: 0,
        resting: false,
        alive,
    }
}

fn eval_closed_form_inner<M: DetMath>(
    chunk: &ClosedFormChunk,
    t: f32,
    params: &BallisticParams,
    floor: &dyn DebrisFloor,
    math: &M,
) -> ClosedFormSample {
    let alive = !(params.lifetime.is_finite() && params.lifetime > 0.0 && t >= params.lifetime);
    if !t.is_finite() || t <= 0.0 {
        return initial_closed_form_sample(chunk, alive);
    }

    let g = if params.gravity.is_finite() && params.gravity > 0.0 {
        params.gravity
    } else {
        0.0
    };
    let mut p = chunk.origin;
    let mut v = chunk.velocity;
    let mut rot = chunk.orientation;
    let mut w = chunk.angular_velocity;
    let mut rem = t;
    let mut bounces: u8 = 0;

    let max_arcs = usize::from(params.max_bounces).saturating_add(1);
    for _ in 0..max_arcs {
        let floor_opt = floor.rest_floor(p[0], p[2], p[1], chunk.half_height);
        let t_hit = match floor_opt {
            Some(fy) if fy.is_finite() => {
                let rest_y = fy + chunk.half_height;
                if p[1] <= rest_y && v[1] <= 0.0 {
                    0.0
                } else if g == 0.0 {
                    if v[1] < 0.0 {
                        det_max((rest_y - p[1]) / v[1], 0.0)
                    } else {
                        f32::INFINITY
                    }
                } else {
                    let disc = v[1] * v[1] + 2.0 * g * (p[1] - rest_y);
                    if disc >= 0.0 {
                        det_max((v[1] + sqrt(disc)) / g, 0.0)
                    } else {
                        f32::INFINITY
                    }
                }
            }
            _ => f32::INFINITY,
        };

        if rem < t_hit {
            let drag_scale = if params.linear_drag.is_finite() && params.linear_drag > 0.0 {
                DetMath::exp(math, -params.linear_drag * rem)
            } else {
                1.0
            };
            let pos = [
                p[0] + v[0] * rem * drag_scale,
                p[1] + v[1] * rem - 0.5 * g * rem * rem,
                p[2] + v[2] * rem * drag_scale,
            ];
            let vel = [v[0] * drag_scale, v[1] - g * rem, v[2] * drag_scale];
            let orientation = [rot[0] + w[0] * rem, rot[1] + w[1] * rem, rot[2] + w[2] * rem];
            return ClosedFormSample {
                position: pos,
                orientation,
                velocity: vel,
                angular_velocity: w,
                bounces,
                resting: false,
                alive,
            };
        }

        // Advance to impact point.
        let drag_scale = if params.linear_drag.is_finite() && params.linear_drag > 0.0 {
            DetMath::exp(math, -params.linear_drag * t_hit)
        } else {
            1.0
        };
        let hit_x = p[0] + v[0] * t_hit * drag_scale;
        let hit_z = p[2] + v[2] * t_hit * drag_scale;
        if !hit_x.is_finite() || !hit_z.is_finite() {
            return initial_closed_form_sample(chunk, alive);
        }
        let hit_floor = floor
            .rest_floor(hit_x, hit_z, p[1], chunk.half_height)
            .or(floor_opt)
            .unwrap_or(0.0);
        let rest_y = hit_floor + chunk.half_height;
        if !rest_y.is_finite() {
            return initial_closed_form_sample(chunk, alive);
        }
        p = [hit_x, rest_y, hit_z];
        v = [v[0] * drag_scale, v[1] - g * t_hit, v[2] * drag_scale];
        rot = [
            rot[0] + w[0] * t_hit,
            rot[1] + w[1] * t_hit,
            rot[2] + w[2] * t_hit,
        ];
        rem -= t_hit;
        bounces = bounces.saturating_add(1);

        let ctx = BounceContext {
            position: p,
            velocity: v,
            angular_velocity: w,
            floor_y: hit_floor,
            bounce_index: bounces,
            restitution: params.restitution,
            tangential_damping: params.tangential_damping,
            angular_damping: params.angular_damping,
            rest_speed: params.rest_speed,
        };
        let res = params.bounce_rule.resolve(ctx);
        if res.resting || bounces > params.max_bounces {
            return ClosedFormSample {
                position: [p[0], rest_y, p[2]],
                orientation: rot,
                velocity: [0.0, 0.0, 0.0],
                angular_velocity: [0.0, 0.0, 0.0],
                bounces,
                resting: true,
                alive,
            };
        }
        v = res.velocity;
        w = res.angular_velocity;
        // A supported, non-rebounding response consumes the remaining time rather than
        // reporting the same zero-time impact repeatedly.
        if v[1] <= 0.0 {
            let drag_scale = if params.linear_drag.is_finite() && params.linear_drag > 0.0 {
                DetMath::exp(math, -params.linear_drag * rem)
            } else {
                1.0
            };
            let position = [
                p[0] + v[0] * rem * drag_scale,
                p[1],
                p[2] + v[2] * rem * drag_scale,
            ];
            let velocity = [v[0] * drag_scale, 0.0, v[2] * drag_scale];
            let resting =
                velocity[0] * velocity[0] + velocity[2] * velocity[2] < params.rest_speed * params.rest_speed;
            return ClosedFormSample {
                position,
                orientation: [rot[0] + w[0] * rem, rot[1] + w[1] * rem, rot[2] + w[2] * rem],
                velocity: if resting { [0.0; 3] } else { velocity },
                angular_velocity: if resting { [0.0; 3] } else { w },
                bounces,
                resting,
                alive,
            };
        }
    }

    ClosedFormSample {
        position: p,
        orientation: rot,
        velocity: [0.0, 0.0, 0.0],
        angular_velocity: [0.0, 0.0, 0.0],
        bounces,
        resting: true,
        alive,
    }
}

/// Scalar algebra for the single generic stepped ballistic integrator ([`step_chunk`]).
///
/// Two implementations ship:
/// - [`F32Scalar`]: Strict `f32` (meters, radians, m/s, rad/s);
/// - [`FixedScalar`]: integer millimeters, milliradians, Q10 velocity per tick (`1024 = 1 mm/tick`),
///   gravity rounded once per step.
pub trait PoseScalar: Copy + PartialEq + fmt::Debug {
    /// Stored 3D vector in this scalar's units (position, orientation, velocity).
    type Vec3: Copy + PartialEq + fmt::Debug + StateHash;
    /// Stored scalar extent (vertical half-height).
    type Extent: Copy + PartialEq + fmt::Debug + StateHash;

    /// Convert meters to this scalar's position representation.
    fn pos_from_m(m: [f32; 3]) -> Self::Vec3;
    /// Convert this scalar's position representation to meters.
    fn pos_to_m(v: Self::Vec3) -> [f32; 3];
    /// Convert radians to this scalar's orientation representation.
    fn rot_from_rad(rad: [f32; 3]) -> Self::Vec3;
    /// Convert this scalar's orientation representation to radians.
    fn rot_to_rad(v: Self::Vec3) -> [f32; 3];
    /// Convert linear velocity (m/s) at step `dt` to this scalar's velocity representation.
    fn vel_from_m_s(v: [f32; 3], dt: f32) -> Self::Vec3;
    /// Convert this scalar's linear velocity at step `dt` to m/s.
    fn vel_to_m_s(v: Self::Vec3, dt: f32) -> [f32; 3];
    /// Convert angular velocity (rad/s) at step `dt` to this scalar's representation.
    fn ang_vel_from_rad_s(w: [f32; 3], dt: f32) -> Self::Vec3;
    /// Convert this scalar's angular velocity at step `dt` to rad/s.
    fn ang_vel_to_rad_s(w: Self::Vec3, dt: f32) -> [f32; 3];
    /// Convert vertical half-height in meters to this scalar's extent.
    fn extent_from_m(h: f32) -> Self::Extent;
    /// Convert vertical half-height extent to meters.
    fn extent_to_m(h: Self::Extent) -> f32;
    /// Zero 3-vector.
    fn zero_vec() -> Self::Vec3;

    /// Advance `(pos, rot, vel, ang_vel)` by one step `dt` under `params` (gravity and drag).
    fn integrate_flight(
        pos: &mut Self::Vec3,
        rot: &mut Self::Vec3,
        vel: &mut Self::Vec3,
        ang_vel: &mut Self::Vec3,
        params: &BallisticParams,
        dt: f32,
    );

    /// Test and resolve ground contact against `floor_y_m` (meters) using `params.bounce_rule`.
    /// Returns `true` if a floor impact occurred (and sets `*resting` if settled).
    #[allow(clippy::too_many_arguments)]
    fn resolve_ground_clamp(
        pos: &mut Self::Vec3,
        vel: &mut Self::Vec3,
        ang_vel: &mut Self::Vec3,
        half_height: Self::Extent,
        floor_y_m: f32,
        bounces: &mut u8,
        resting: &mut bool,
        params: &BallisticParams,
        dt: f32,
    ) -> bool;

    /// Save a vector into a snapshot writer.
    fn save_vec(v: &Self::Vec3, w: &mut DetWriter);
    /// Load a vector from a snapshot reader.
    fn load_vec(r: &mut DetReader<'_>) -> Result<Self::Vec3, DetStateError>;
    /// Save an extent into a snapshot writer.
    fn save_extent(e: &Self::Extent, w: &mut DetWriter);
    /// Load an extent from a snapshot reader.
    fn load_extent(r: &mut DetReader<'_>) -> Result<Self::Extent, DetStateError>;
}

/// Strict `f32` scalar arm for [`step_chunk`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct F32Scalar;

impl PoseScalar for F32Scalar {
    type Vec3 = [f32; 3];
    type Extent = f32;

    fn pos_from_m(m: [f32; 3]) -> [f32; 3] {
        m
    }
    fn pos_to_m(v: [f32; 3]) -> [f32; 3] {
        v
    }
    fn rot_from_rad(rad: [f32; 3]) -> [f32; 3] {
        rad
    }
    fn rot_to_rad(v: [f32; 3]) -> [f32; 3] {
        v
    }
    fn vel_from_m_s(v: [f32; 3], _dt: f32) -> [f32; 3] {
        v
    }
    fn vel_to_m_s(v: [f32; 3], _dt: f32) -> [f32; 3] {
        v
    }
    fn ang_vel_from_rad_s(w: [f32; 3], _dt: f32) -> [f32; 3] {
        w
    }
    fn ang_vel_to_rad_s(w: [f32; 3], _dt: f32) -> [f32; 3] {
        w
    }
    fn extent_from_m(h: f32) -> f32 {
        h
    }
    fn extent_to_m(h: f32) -> f32 {
        h
    }
    fn zero_vec() -> [f32; 3] {
        [0.0, 0.0, 0.0]
    }

    fn integrate_flight(
        pos: &mut [f32; 3],
        rot: &mut [f32; 3],
        vel: &mut [f32; 3],
        ang_vel: &mut [f32; 3],
        params: &BallisticParams,
        dt: f32,
    ) {
        *vel = step_ballistic_velocity(
            *vel,
            params.gravity,
            params.air_density,
            params.quadratic_drag,
            dt,
        );
        pos[0] += vel[0] * dt;
        pos[1] += vel[1] * dt;
        pos[2] += vel[2] * dt;
        rot[0] += ang_vel[0] * dt;
        rot[1] += ang_vel[1] * dt;
        rot[2] += ang_vel[2] * dt;
    }

    fn resolve_ground_clamp(
        pos: &mut [f32; 3],
        vel: &mut [f32; 3],
        ang_vel: &mut [f32; 3],
        half_height: f32,
        floor_y_m: f32,
        bounces: &mut u8,
        resting: &mut bool,
        params: &BallisticParams,
        _dt: f32,
    ) -> bool {
        let rest_y = floor_y_m + half_height;
        if pos[1] > rest_y || vel[1] > 0.0 {
            return false;
        }
        pos[1] = rest_y;
        *bounces = bounces.saturating_add(1);
        let res = params.bounce_rule.resolve(BounceContext {
            position: *pos,
            velocity: *vel,
            angular_velocity: *ang_vel,
            floor_y: floor_y_m,
            bounce_index: *bounces,
            restitution: params.restitution,
            tangential_damping: params.tangential_damping,
            angular_damping: params.angular_damping,
            rest_speed: params.rest_speed,
        });
        if res.resting || *bounces > params.max_bounces {
            *vel = [0.0, 0.0, 0.0];
            *ang_vel = [0.0, 0.0, 0.0];
            *resting = true;
        } else {
            *vel = res.velocity;
            *ang_vel = res.angular_velocity;
        }
        true
    }

    fn save_vec(v: &[f32; 3], w: &mut DetWriter) {
        w.f32(v[0]);
        w.f32(v[1]);
        w.f32(v[2]);
    }
    fn load_vec(r: &mut DetReader<'_>) -> Result<[f32; 3], DetStateError> {
        Ok([r.f32()?, r.f32()?, r.f32()?])
    }
    fn save_extent(e: &f32, w: &mut DetWriter) {
        w.f32(*e);
    }
    fn load_extent(r: &mut DetReader<'_>) -> Result<f32, DetStateError> {
        r.f32()
    }
}

/// Integer fixed-point scalar arm for [`step_chunk`]:
/// - position in millimeters (`i32`, `1000 = 1 m`);
/// - orientation in milliradians (`i32`, `1000 = 1 rad`);
/// - linear velocity in Q10 mm/tick (`i32`, `1024 = 1 mm/tick`);
/// - angular velocity in mrad/tick (`i32`);
/// - gravity rounded once per step to integer `mm/s²`, then converted to Q10 mm/tick²;
/// - quadratic drag after gravity: convert Q10 velocity to m/s, apply
///   [`step_ballistic_velocity`] with zero additional gravity, then round back to Q10;
/// - displacement is the arithmetic right shift of the resulting Q10 velocity by 10.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FixedScalar;

impl FixedScalar {
    /// Gravity in Q10 mm/tick²: round gravity to `mm/s²` with `round_to_grid(g, 0.001)`;
    /// set `hz = max(round(1 / dt), 1)` and divide `g_mm_s2 * 1024` by `hz * hz`, rounding
    /// half away from zero. Tick frequencies are thus rounded to an integer before scaling.
    #[must_use]
    pub fn gravity_q10_per_tick(gravity_m_s2: f32, dt: f32) -> i32 {
        if !(gravity_m_s2.is_finite() && gravity_m_s2 > 0.0 && dt.is_finite() && dt > 0.0) {
            return 0;
        }
        let g_mm_s2 = i64::from(round_to_grid(gravity_m_s2, 0.001));
        let hz = i64::from(core::cmp::max(round_to_grid(1.0 / dt, 1.0), 1));
        let denom = hz * hz;
        let num = g_mm_s2.saturating_mul(i64::from(Q10_ONE));
        // Half-away-from-zero integer division for non-negative gravity.
        let rounded = (num.saturating_add(denom / 2)) / denom;
        rounded.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    }
}

impl PoseScalar for FixedScalar {
    type Vec3 = [i32; 3];
    type Extent = i32;

    fn pos_from_m(m: [f32; 3]) -> [i32; 3] {
        [
            round_to_grid(m[0], 0.001),
            round_to_grid(m[1], 0.001),
            round_to_grid(m[2], 0.001),
        ]
    }
    fn pos_to_m(v: [i32; 3]) -> [f32; 3] {
        [
            from_grid(v[0], 0.001),
            from_grid(v[1], 0.001),
            from_grid(v[2], 0.001),
        ]
    }
    fn rot_from_rad(rad: [f32; 3]) -> [i32; 3] {
        [
            round_to_grid(rad[0], 0.001),
            round_to_grid(rad[1], 0.001),
            round_to_grid(rad[2], 0.001),
        ]
    }
    fn rot_to_rad(v: [i32; 3]) -> [f32; 3] {
        [
            from_grid(v[0], 0.001),
            from_grid(v[1], 0.001),
            from_grid(v[2], 0.001),
        ]
    }
    fn vel_from_m_s(v: [f32; 3], dt: f32) -> [i32; 3] {
        let unit = if dt.is_finite() && dt > 0.0 {
            0.001 / (dt * Q10_ONE as f32)
        } else {
            0.001 * 60.0 / Q10_ONE as f32
        };
        [
            round_to_grid(v[0], unit),
            round_to_grid(v[1], unit),
            round_to_grid(v[2], unit),
        ]
    }
    fn vel_to_m_s(v: [i32; 3], dt: f32) -> [f32; 3] {
        let unit = if dt.is_finite() && dt > 0.0 {
            0.001 / (dt * Q10_ONE as f32)
        } else {
            0.001 * 60.0 / Q10_ONE as f32
        };
        [
            from_grid(v[0], unit),
            from_grid(v[1], unit),
            from_grid(v[2], unit),
        ]
    }
    fn ang_vel_from_rad_s(w: [f32; 3], dt: f32) -> [i32; 3] {
        let unit = if dt.is_finite() && dt > 0.0 {
            0.001 / dt
        } else {
            0.001 * 60.0
        };
        [
            round_to_grid(w[0], unit),
            round_to_grid(w[1], unit),
            round_to_grid(w[2], unit),
        ]
    }
    fn ang_vel_to_rad_s(w: [i32; 3], dt: f32) -> [f32; 3] {
        let unit = if dt.is_finite() && dt > 0.0 {
            0.001 / dt
        } else {
            0.001 * 60.0
        };
        [
            from_grid(w[0], unit),
            from_grid(w[1], unit),
            from_grid(w[2], unit),
        ]
    }
    fn extent_from_m(h: f32) -> i32 {
        round_to_grid(h, 0.001)
    }
    fn extent_to_m(h: i32) -> f32 {
        from_grid(h, 0.001)
    }
    fn zero_vec() -> [i32; 3] {
        [0, 0, 0]
    }

    fn integrate_flight(
        pos: &mut [i32; 3],
        rot: &mut [i32; 3],
        vel: &mut [i32; 3],
        ang_vel: &mut [i32; 3],
        params: &BallisticParams,
        dt: f32,
    ) {
        let g_q10 = Self::gravity_q10_per_tick(params.gravity, dt);
        vel[1] = vel[1].saturating_sub(g_q10);
        if params.air_density.is_finite()
            && params.air_density > 0.0
            && params.quadratic_drag.drag_per_m.is_finite()
            && params.quadratic_drag.drag_per_m > 0.0
            && params.quadratic_drag.ref_air.is_finite()
            && params.quadratic_drag.ref_air > 0.0
        {
            *vel = Self::vel_from_m_s(
                step_ballistic_velocity(
                    Self::vel_to_m_s(*vel, dt),
                    0.0,
                    params.air_density,
                    params.quadratic_drag,
                    dt,
                ),
                dt,
            );
        }
        // Integer Q10 displacement per tick: arithmetic right shift by 10 converts Q10 mm/tick to mm.
        pos[0] = pos[0].saturating_add(vel[0] >> Q10_SHIFT);
        pos[1] = pos[1].saturating_add(vel[1] >> Q10_SHIFT);
        pos[2] = pos[2].saturating_add(vel[2] >> Q10_SHIFT);
        rot[0] = rot[0].saturating_add(ang_vel[0]);
        rot[1] = rot[1].saturating_add(ang_vel[1]);
        rot[2] = rot[2].saturating_add(ang_vel[2]);
    }

    fn resolve_ground_clamp(
        pos: &mut [i32; 3],
        vel: &mut [i32; 3],
        ang_vel: &mut [i32; 3],
        half_height: i32,
        floor_y_m: f32,
        bounces: &mut u8,
        resting: &mut bool,
        params: &BallisticParams,
        dt: f32,
    ) -> bool {
        let floor_mm = round_to_grid(floor_y_m, 0.001);
        let rest_y_mm = floor_mm.saturating_add(half_height);
        if pos[1] > rest_y_mm || vel[1] > 0 {
            return false;
        }
        pos[1] = rest_y_mm;
        *bounces = bounces.saturating_add(1);
        let res = params.bounce_rule.resolve(BounceContext {
            position: Self::pos_to_m(*pos),
            velocity: Self::vel_to_m_s(*vel, dt),
            angular_velocity: Self::ang_vel_to_rad_s(*ang_vel, dt),
            floor_y: floor_y_m,
            bounce_index: *bounces,
            restitution: params.restitution,
            tangential_damping: params.tangential_damping,
            angular_damping: params.angular_damping,
            rest_speed: params.rest_speed,
        });
        if res.resting || *bounces > params.max_bounces {
            *vel = [0, 0, 0];
            *ang_vel = [0, 0, 0];
            *resting = true;
        } else {
            *vel = Self::vel_from_m_s(res.velocity, dt);
            *ang_vel = Self::ang_vel_from_rad_s(res.angular_velocity, dt);
        }
        true
    }

    fn save_vec(v: &[i32; 3], w: &mut DetWriter) {
        w.i32(v[0]);
        w.i32(v[1]);
        w.i32(v[2]);
    }
    fn load_vec(r: &mut DetReader<'_>) -> Result<[i32; 3], DetStateError> {
        Ok([r.i32()?, r.i32()?, r.i32()?])
    }
    fn save_extent(e: &i32, w: &mut DetWriter) {
        w.i32(*e);
    }
    fn load_extent(r: &mut DetReader<'_>) -> Result<i32, DetStateError> {
        r.i32()
    }
}

/// One stepped ballistic chunk, generic over [`PoseScalar`] (`F32Scalar` or `FixedScalar`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SteppedChunk<S: PoseScalar> {
    /// Position in `S`'s units.
    pub position: S::Vec3,
    /// Orientation in `S`'s units.
    pub orientation: S::Vec3,
    /// Linear velocity in `S`'s units.
    pub velocity: S::Vec3,
    /// Angular velocity in `S`'s units.
    pub angular_velocity: S::Vec3,
    /// Vertical half-extent above the rest floor.
    pub half_height: S::Extent,
    /// Floor impacts completed so far.
    pub bounces: u8,
    /// True once settled on the floor; cleared by dirty-cell re-settling.
    pub resting: bool,
}

impl<S: PoseScalar> SteppedChunk<S> {
    /// Construct from SI meters, radians, m/s, rad/s and step size `dt`.
    #[must_use]
    pub fn from_si(
        position_m: [f32; 3],
        orientation_rad: [f32; 3],
        velocity_m_s: [f32; 3],
        angular_velocity_rad_s: [f32; 3],
        half_height_m: f32,
        dt: f32,
    ) -> Self {
        Self {
            position: S::pos_from_m(position_m),
            orientation: S::rot_from_rad(orientation_rad),
            velocity: S::vel_from_m_s(velocity_m_s, dt),
            angular_velocity: S::ang_vel_from_rad_s(angular_velocity_rad_s, dt),
            half_height: S::extent_from_m(half_height_m),
            bounces: 0,
            resting: false,
        }
    }

    /// World position in meters.
    #[must_use]
    pub fn position_m(&self) -> [f32; 3] {
        S::pos_to_m(self.position)
    }

    /// World orientation angles in radians.
    #[must_use]
    pub fn orientation_rad(&self) -> [f32; 3] {
        S::rot_to_rad(self.orientation)
    }

    /// World linear velocity in m/s at step `dt`.
    #[must_use]
    pub fn velocity_m_s(&self, dt: f32) -> [f32; 3] {
        S::vel_to_m_s(self.velocity, dt)
    }

    /// Wake this chunk so the next [`step_chunk`] re-queries `rest_floor` and re-settles it.
    pub fn wake_for_resettle(&mut self) {
        self.resting = false;
    }

    pub(crate) fn save(&self, w: &mut DetWriter) {
        S::save_vec(&self.position, w);
        S::save_vec(&self.orientation, w);
        S::save_vec(&self.velocity, w);
        S::save_vec(&self.angular_velocity, w);
        S::save_extent(&self.half_height, w);
        w.u8(self.bounces);
        w.bool(self.resting);
    }

    pub(crate) fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            position: S::load_vec(r)?,
            orientation: S::load_vec(r)?,
            velocity: S::load_vec(r)?,
            angular_velocity: S::load_vec(r)?,
            half_height: S::load_extent(r)?,
            bounces: r.u8()?,
            resting: r.bool()?,
        })
    }
}

impl<S: PoseScalar> StateHash for SteppedChunk<S> {
    fn hash_into(&self, mix: &mut Mix) {
        self.position.hash_into(mix);
        self.orientation.hash_into(mix);
        self.velocity.hash_into(mix);
        self.angular_velocity.hash_into(mix);
        self.half_height.hash_into(mix);
        mix.u64(u64::from(self.bounces));
        mix.u64(u64::from(self.resting));
    }
}

/// The flight and floor rules [`step_chunk_with`] runs on a [`SteppedChunk<S>`].
///
/// [`BallisticParams`] is the rule set for both scalar arms (it calls [`PoseScalar::integrate_flight`]
/// and [`PoseScalar::resolve_ground_clamp`]); [`super::fixed::FixedStep`] is the integer rule set on
/// [`FixedScalar`] with every constant a [`super::fixed::FixedDebrisParams`] field.
pub trait ChunkStepRules<S: PoseScalar> {
    /// Advance the chunk's pose and velocities by one step `dt` in the air.
    fn integrate(&self, chunk: &mut SteppedChunk<S>, dt: f32);

    /// The point, in meters, at which the floor is queried for this step: `previous` is the chunk
    /// before [`ChunkStepRules::integrate`], `current` after it.
    fn floor_probe_m(&self, previous: &SteppedChunk<S>, current: &SteppedChunk<S>) -> [f32; 3];

    /// Resolve floor contact against `floor_y` (meters, as `DebrisFloor::rest_floor` returned it;
    /// `None` = no floor under the probe). Returns `true` if a floor impact occurred.
    fn resolve(&self, chunk: &mut SteppedChunk<S>, floor_y: Option<f32>, dt: f32) -> bool;
}

impl<S: PoseScalar> ChunkStepRules<S> for BallisticParams {
    fn integrate(&self, chunk: &mut SteppedChunk<S>, dt: f32) {
        S::integrate_flight(
            &mut chunk.position,
            &mut chunk.orientation,
            &mut chunk.velocity,
            &mut chunk.angular_velocity,
            self,
            dt,
        );
    }

    fn floor_probe_m(&self, _previous: &SteppedChunk<S>, current: &SteppedChunk<S>) -> [f32; 3] {
        S::pos_to_m(current.position)
    }

    fn resolve(&self, chunk: &mut SteppedChunk<S>, floor_y: Option<f32>, dt: f32) -> bool {
        match floor_y.filter(|y| y.is_finite()) {
            Some(floor_y) => S::resolve_ground_clamp(
                &mut chunk.position,
                &mut chunk.velocity,
                &mut chunk.angular_velocity,
                chunk.half_height,
                floor_y,
                &mut chunk.bounces,
                &mut chunk.resting,
                self,
                dt,
            ),
            None => false,
        }
    }
}

/// The ONE stepped ballistic function, generic over [`PoseScalar`] (`F32Scalar` or `FixedScalar`),
/// resolving floor contact through `DebrisFloor::rest_floor` (`ChunkCollide::GroundClampOnly`).
///
/// Resting chunks skip integration until woken (for example by a dirty-cell re-settle pass).
/// Fixed-point velocities are per tick: use the same `dt` used by [`SteppedChunk::from_si`].
/// Standalone callers and floor/bounce hooks preserve round-to-nearest and gradual underflow.
/// Each scalar arm is deterministic across targets; the two representations have different bits
/// and rounding rules.
/// Returns `true` if a floor impact occurred on this step.
pub fn step_chunk<S: PoseScalar>(
    chunk: &mut SteppedChunk<S>,
    params: &BallisticParams,
    dt: f32,
    floor: &dyn DebrisFloor,
) -> bool {
    step_chunk_with(chunk, params, dt, floor)
}

/// [`step_chunk`] under any [`ChunkStepRules`]: the one operation sequence every stepped chunk
/// runs, in this order:
///
/// 1. return `false` if the chunk rests or `dt` is not finite and above 0;
/// 2. [`ChunkStepRules::integrate`];
/// 3. restore the previous state and return `false` if any converted component is not finite;
/// 4. query `DebrisFloor::rest_floor` at [`ChunkStepRules::floor_probe_m`] with the chunk's
///    half-height in meters;
/// 5. [`ChunkStepRules::resolve`] against that floor;
/// 6. the finite check of step 3 again.
pub fn step_chunk_with<S: PoseScalar, R: ChunkStepRules<S> + ?Sized>(
    chunk: &mut SteppedChunk<S>,
    rules: &R,
    dt: f32,
    floor: &dyn DebrisFloor,
) -> bool {
    if chunk.resting || !(dt.is_finite() && dt > 0.0) {
        return false;
    }
    let previous = *chunk;
    rules.integrate(chunk, dt);
    if !stepped_state_is_finite(chunk, dt) {
        *chunk = previous;
        return false;
    }
    let probe = rules.floor_probe_m(&previous, chunk);
    let half_m = S::extent_to_m(chunk.half_height);
    let floor_y = floor.rest_floor(probe[0], probe[2], probe[1], half_m);
    let hit = rules.resolve(chunk, floor_y, dt);
    if !stepped_state_is_finite(chunk, dt) {
        *chunk = previous;
        return false;
    }
    hit
}

fn stepped_state_is_finite<S: PoseScalar>(chunk: &SteppedChunk<S>, dt: f32) -> bool {
    S::pos_to_m(chunk.position).iter().all(|v| v.is_finite())
        && S::rot_to_rad(chunk.orientation).iter().all(|v| v.is_finite())
        && S::vel_to_m_s(chunk.velocity, dt).iter().all(|v| v.is_finite())
        && S::ang_vel_to_rad_s(chunk.angular_velocity, dt)
            .iter()
            .all(|v| v.is_finite())
}
