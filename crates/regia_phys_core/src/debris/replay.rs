// SPDX-License-Identifier: MPL-2.0
//! Tick-replayed ballistic debris: deterministic piece trajectories as a pure function of spawn draws,
//! elapsed ticks, parameters and a shared floor hook (ADR-14357).
//!
//! Each piece of a burst is identified by `(EntityId, index)`. Four `[0, 1)` draws are generated from
//! `(id, index)` with SplitMix64 ([`debris_draws`]), mapping to an initial velocity around
//! [`DebrisParams::throw`] plus uniform per-axis [`DebrisParams::spread`] and a starting tumble
//! angle. [`tick_replay_at`] integrates `0..age` fixed ticks of `dt = 1.0 / tick_hz.max(1) as f32` with
//! gravity, linear floor-crossing interpolation, a parameterized [`BounceRule`] and a parameterized
//! [`RestRule`].
//!
//! ## Exact operation order
//!
//! Every floating-point operation is single-precision IEEE 754 with no fused multiply-add, no
//! platform transcendentals. Strict establishes round-to-nearest and gradual underflow; Fast
//! requires those FP controls on entry. Equality requires identical callbacks and operation order.
//! Callback code must not change FP controls or use fused/fast math.
//!
//! The historical endpoint rule has this exact operation order:
//!
//! 1. **Draws (`debris_draws`)**:
//!    ```text
//!    state = ((u64::from(id.index) << 32) | u64::from(id.generation))
//!          ^ u64::from(index).wrapping_add(1).wrapping_mul(0xD1B5_4A32_D192_ED03)
//!    for k in 0..4:
//!        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15)
//!        z = state
//!        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9)
//!        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB)
//!        z ^= z >> 31
//!        out[k] = (z >> 40) as f32 / (1u32 << 24) as f32
//!    ```
//! 2. **Initial velocity**: with `[a, b, c, start] = debris_draws(id, index)`:
//!    ```text
//!    draw = [a * 2.0 - 1.0, b * 2.0 - 1.0, c * 2.0 - 1.0]
//!    v = (throw.x + spread.x * draw[0],
//!         throw.y + spread.y * draw[1],
//!         throw.z + spread.z * draw[2])
//!    ```
//! 3. **Per tick `tick in 0..age`** (`dt = 1.0 / tick_hz.max(1) as f32`):
//!    - Gravity: `v.c += gravity.c * dt` per component `x, y, z`.
//!    - Trial end: `end.c = pos.c + v.c * dt`.
//!    - Floor test: query `floor_at(pos)` (`f0`) and `floor_at(end)` (`f1`). A crossing occurs when
//!      both return `Some`, `v.y <= 0.0` and `end.y <= f1.height`.
//!    - Crossing share:
//!      ```text
//!      above = det_max(pos.y - f0.height, 0.0)
//!      under = f1.height - end.y
//!      share = above / det_max(above + under, f32::MIN_POSITIVE)
//!      ```
//!    - Advance to impact: `pos.c = pos.c + v.c * (dt * share)`.
//!    - Bounce: `v = bounce_rule.apply(v, f1.normal, restitution)`.
//!    - Remainder of tick: `pos.c = pos.c + v.c * (dt * (1.0 - share))`.
//!    - Rest test: increment `bounces`; if `rest_rule.is_at_rest(ctx)` holds, record
//!      `landed = Some(tick + 1)` and stop stepping.
//! 4. **Tumble**: `flown = landed.unwrap_or(age)`,
//!    `tumble = start * TAU + tumble_rate * (flown as f32) * dt` (left-to-right `f32`).
//!
//! ## Swept replay
//!
//! [`ReplayCollision::Swept`] applies the same gravity update, then projects a below-support start
//! to the selected height. For each remaining segment it requests the earliest incoming hit,
//! assigns the hit position, applies the bounce rule, and tests rest at the impact (before any
//! remainder). Rest queries zero-height point clearance and replaces `pos.y` only when the returned
//! height is at least the contact height; a lower selected deck cannot overwrite the swept hit.
//! Otherwise `remaining *= 1.0 - hit.fraction` and the next sweep handles subsequent
//! impacts. Each product, addition, subtraction, and division rounds separately to f32.
//! Tangential/outgoing contacts are not impacts. A stationary recovered point is supported but
//! not marked landed without an incoming collision. Exhausted tick/impact/triangle budgets return
//! errors. This is discrete Euler replay, not continuous ballistic motion.
//!
//! ## Floor hook
//!
//! [`DebrisFloor`] shares support, swept contact, and rest queries across debris tiers.
//! [`super::floor::FloorQueryAdapter`] selects layered or explicit raw-grid support and uses
//! clearance-aware rest. Its complete sweep hook must cover the same geometry, including holes
//! and displacement. Two-triangle height grids supply cell/triangle sweeps; bilinear/custom
//! grids and height-only closures require a complete custom sweep and otherwise return an error.
//! Legacy endpoint replay still accepts height-only closures, including its known limitations.

use core::fmt;

use super::error::DebrisError;
use crate::arena::EntityId;
use crate::det_math::Mode;
use crate::float::det_max;
use crate::hash::{Mix, StateHash};
use crate::linalg::Vec3;
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

pub use super::floor::{DebrisFloor, DebrisFloorSample, FlatFloor, HeightFnFloor};

/// How a ballistic debris piece reflects its velocity on a floor crossing.
///
/// Every built-in variant computes `into = v.x * n.x + v.y * n.y + v.z * n.z` (left-to-right `f32`,
/// no fused multiply-add).
#[derive(Clone, Copy, Default)]
pub enum BounceRule {
    /// Isotropic damping and reflection scaled by [`DebrisParams::restitution`] (`k`):
    ///
    /// ```text
    /// into = v.x * n.x + v.y * n.y + v.z * n.z
    /// v'.x = k * v.x - 2.0 * k * into * n.x
    /// v'.y = k * v.y - 2.0 * k * into * n.y
    /// v'.z = k * v.z - 2.0 * k * into * n.z
    /// ```
    ///
    /// Evaluated strictly left to right (`(((2.0 * k) * into) * n.c)`).
    #[default]
    Uniform,
    /// Separate tangential retention (`tangential`, `t`) and normal restitution
    /// ([`DebrisParams::restitution`], `k`):
    ///
    /// ```text
    /// into = v.x * n.x + v.y * n.y + v.z * n.z
    /// vt.c = v.c - into * n.c
    /// v'.c = t * vt.c - k * into * n.c
    /// ```
    Split {
        /// Fraction of tangential velocity preserved across a bounce.
        tangential: f32,
    },
    /// Caller-supplied reflection function `(velocity, normal, restitution) -> velocity`, evaluated
    /// inside the Strict arithmetic rules.
    Custom(fn(Vec3, Vec3, f32) -> Vec3),
}

impl PartialEq for BounceRule {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::Uniform, Self::Uniform) => true,
            (Self::Split { tangential: a }, Self::Split { tangential: b }) => a == b,
            (Self::Custom(a), Self::Custom(b)) => core::ptr::fn_addr_eq(a, b),
            _ => false,
        }
    }
}

impl fmt::Debug for BounceRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Uniform => f.write_str("Uniform"),
            Self::Split { tangential } => f.debug_struct("Split").field("tangential", &tangential).finish(),
            Self::Custom(func) => f.debug_tuple("Custom").field(&(func as *const ())).finish(),
        }
    }
}

impl BounceRule {
    /// Applies this bounce rule to incoming `velocity` against floor outward `normal` with
    /// restitution `k`.
    ///
    /// This low-level formula requires a unit normal and representable intermediates.
    /// [`tick_replay_at`] validates its inputs and checks the returned velocity for overflow.
    #[must_use]
    pub fn apply(self, velocity: Vec3, normal: Vec3, k: f32) -> Vec3 {
        match self {
            Self::Uniform => {
                let into = velocity.x * normal.x + velocity.y * normal.y + velocity.z * normal.z;
                Vec3::new(
                    k * velocity.x - 2.0 * k * into * normal.x,
                    k * velocity.y - 2.0 * k * into * normal.y,
                    k * velocity.z - 2.0 * k * into * normal.z,
                )
            }
            Self::Split { tangential } => {
                let into = velocity.x * normal.x + velocity.y * normal.y + velocity.z * normal.z;
                let tx = velocity.x - into * normal.x;
                let ty = velocity.y - into * normal.y;
                let tz = velocity.z - into * normal.z;
                Vec3::new(
                    tangential * tx - k * into * normal.x,
                    tangential * ty - k * into * normal.y,
                    tangential * tz - k * into * normal.z,
                )
            }
            Self::Custom(func) => func(velocity, normal, k),
        }
    }
}

/// Inputs passed to a custom [`RestRule::Custom`] predicate immediately after a bounce.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RestContext {
    /// Post-bounce velocity, meters per second.
    pub velocity: Vec3,
    /// Outward surface normal at the bounce point.
    pub normal: Vec3,
    /// One-based bounce count including the current bounce.
    pub bounces: u32,
    /// One-based tick index of the current bounce (`tick + 1`).
    pub tick: u32,
    /// Configured [`DebrisParams::rest_speed`] threshold, meters per second.
    pub rest_speed: f32,
}

/// Condition that ends bouncing and records `DebrisPiece::landed = Some(tick + 1)`.
///
/// Swept replay evaluates at impact after reflection; legacy replay evaluates after its remainder step.
#[derive(Clone, Copy, Default)]
pub enum RestRule {
    /// Stops when post-bounce vertical speed is below [`DebrisParams::rest_speed`]:
    /// `velocity.y.abs() < rest_speed`.
    #[default]
    VerticalSpeed,
    /// Stops when post-bounce total speed is below [`DebrisParams::rest_speed`], compared without a
    /// square root in left-to-right `f32` order:
    /// `vx * vx + vy * vy + vz * vz < rest_speed * rest_speed`.
    TotalSpeed,
    /// Stops when the post-bounce velocity component along the floor normal is below
    /// [`DebrisParams::rest_speed`]:
    /// `(vx * nx + vy * ny + vz * nz).abs() < rest_speed`.
    NormalSpeed,
    /// Stops once at least `max_bounces` bounces have occurred (`bounces >= max_bounces`).
    BounceCount {
        /// Number of bounces after which the piece comes to rest (`0` or `1` stops on the first).
        max_bounces: u32,
    },
    /// Stops when specific translational kinetic energy falls below `min_energy` (`m^2 / s^2`):
    /// `0.5 * (vx * vx + vy * vy + vz * vz) < min_energy`, evaluated left to right in `f32`.
    EnergyThreshold {
        /// Minimum specific kinetic energy `0.5 * |v|^2` required to keep bouncing.
        min_energy: f32,
    },
    /// Caller-supplied rest predicate evaluated inside the Strict rules.
    Custom(fn(RestContext) -> bool),
}

impl PartialEq for RestRule {
    fn eq(&self, other: &Self) -> bool {
        match (*self, *other) {
            (Self::VerticalSpeed, Self::VerticalSpeed)
            | (Self::TotalSpeed, Self::TotalSpeed)
            | (Self::NormalSpeed, Self::NormalSpeed) => true,
            (Self::BounceCount { max_bounces: a }, Self::BounceCount { max_bounces: b }) => a == b,
            (Self::EnergyThreshold { min_energy: a }, Self::EnergyThreshold { min_energy: b }) => a == b,
            (Self::Custom(a), Self::Custom(b)) => core::ptr::fn_addr_eq(a, b),
            _ => false,
        }
    }
}

impl fmt::Debug for RestRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::VerticalSpeed => f.write_str("VerticalSpeed"),
            Self::TotalSpeed => f.write_str("TotalSpeed"),
            Self::NormalSpeed => f.write_str("NormalSpeed"),
            Self::BounceCount { max_bounces } => f
                .debug_struct("BounceCount")
                .field("max_bounces", &max_bounces)
                .finish(),
            Self::EnergyThreshold { min_energy } => f
                .debug_struct("EnergyThreshold")
                .field("min_energy", &min_energy)
                .finish(),
            Self::Custom(func) => f.debug_tuple("Custom").field(&(func as *const ())).finish(),
        }
    }
}

impl RestRule {
    /// Evaluates whether the piece comes to rest given post-bounce `ctx`.
    #[must_use]
    pub fn is_at_rest(self, ctx: RestContext) -> bool {
        match self {
            Self::VerticalSpeed => ctx.velocity.y.abs() < ctx.rest_speed,
            Self::TotalSpeed => {
                let speed2 = ctx.velocity.x * ctx.velocity.x
                    + ctx.velocity.y * ctx.velocity.y
                    + ctx.velocity.z * ctx.velocity.z;
                speed2 < ctx.rest_speed * ctx.rest_speed
            }
            Self::NormalSpeed => {
                let vn = ctx.velocity.x * ctx.normal.x
                    + ctx.velocity.y * ctx.normal.y
                    + ctx.velocity.z * ctx.normal.z;
                vn.abs() < ctx.rest_speed
            }
            Self::BounceCount { max_bounces } => ctx.bounces >= max_bounces,
            Self::EnergyThreshold { min_energy } => {
                let speed2 = ctx.velocity.x * ctx.velocity.x
                    + ctx.velocity.y * ctx.velocity.y
                    + ctx.velocity.z * ctx.velocity.z;
                0.5 * speed2 < min_energy
            }
            Self::Custom(func) => func(ctx),
        }
    }
}

/// Collision semantics of tick replay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReplayCollision {
    /// Complete segment sweep with penetration recovery and multiple impacts per tick.
    #[default]
    Swept,
    /// Historical endpoint/chord rule, including its below-floor and ridge limitations.
    /// Only for replaying old data whose collision behavior must remain bit-identical.
    LegacyEndpoints,
}

/// Caller-selected work and validation limits. Exhaustion returns a typed error.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplayLimits {
    /// Maximum ticks evaluated per request, including requests over a hole.
    pub max_ticks: u32,
    /// Maximum impacts processed per tick before returning `debris_collision_budget`.
    pub max_impacts_per_tick: u32,
    /// Maximum triangle visits per sweep.
    pub max_triangles: u32,
    /// Allowed absolute error in a returned normal's squared length relative to one.
    pub normal_tolerance: f32,
}
impl Default for ReplayLimits {
    fn default() -> Self {
        Self {
            max_ticks: 4096,
            max_impacts_per_tick: 16,
            max_triangles: 65536,
            normal_tolerance: 0.001,
        }
    }
}

/// Parameters controlling tick-replayed ballistic debris motion.
///
/// Every tuned constant is an explicit field; [`DebrisParams::default`] provides neutral,
/// documented engine defaults.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DebrisParams {
    /// Discrete collision model; historical behavior requires explicit opt-in.
    pub collision: ReplayCollision,
    /// Caller-owned operation budgets and unit-normal tolerance.
    pub limits: ReplayLimits,
    /// Mean initial launch velocity in world space, meters per second.
    pub throw: Vec3,
    /// Per-axis half-range of uniform random launch offset around [`Self::throw`], meters per
    /// second.
    pub spread: Vec3,
    /// Constant tumble angular rate while airborne, radians per second.
    pub tumble_rate: f32,
    /// Bounce velocity damping / normal restitution parameter passed to [`Self::bounce_rule`].
    pub restitution: f32,
    /// Speed threshold in meters per second used by speed-based [`RestRule`] variants.
    pub rest_speed: f32,
    /// Gravitational acceleration in world space, meters per second squared.
    pub gravity: Vec3,
    /// Fixed simulation tick rate in Hz (`dt = 1.0 / tick_hz.max(1) as f32`).
    pub tick_hz: u32,
    /// Velocity reflection rule applied on floor crossings.
    pub bounce_rule: BounceRule,
    /// Condition that stops bouncing and records `DebrisPiece::landed`.
    pub rest_rule: RestRule,
}

impl Default for DebrisParams {
    /// Independently selected illustrative settings for meter-scale visual fragments, not fitted
    /// physical material measurements. A 6 m/s launch under 9.81 m/s² rises about 1.8 m in vacuum;
    /// spread 4/2/4 broadens that visual fan. Four radians/s gives roughly 1.6 seconds per turn.
    /// Restitution 0.4 retains 16% of normal kinetic energy; 0.2 m/s is an illustrative stop
    /// threshold. Gravity 9.81 approximates terrestrial gravity; 60 Hz is a chosen update rate.
    /// Gravity reference: <https://physics.nist.gov/cgi-bin/cuu/Value?gn=>.
    /// All are caller parameters. Work defaults allow 4096 ticks, 16 impacts/tick, 65536 triangles
    /// per sweep and 0.001 squared-normal error; these are adjustable resource/roundoff budgets.
    /// Settings:
    /// - `throw`: `(0, 6, 0)` m/s upward launch
    /// - `spread`: `(4, 2, 4)` m/s horizontal/vertical spread
    /// - `tumble_rate`: `4.0` rad/s
    /// - `restitution`: `0.4`
    /// - `rest_speed`: `0.2` m/s
    /// - `gravity`: `(0, -9.81, 0)` m/s^2
    /// - `tick_hz`: `60` Hz
    /// - `bounce_rule`: [`BounceRule::Uniform`]
    /// - `rest_rule`: [`RestRule::VerticalSpeed`]
    fn default() -> Self {
        Self {
            collision: ReplayCollision::Swept,
            limits: ReplayLimits::default(),
            throw: Vec3::new(0.0, 6.0, 0.0),
            spread: Vec3::new(4.0, 2.0, 4.0),
            tumble_rate: 4.0,
            restitution: 0.4,
            rest_speed: 0.2,
            gravity: Vec3::new(0.0, -9.81, 0.0),
            tick_hz: 60,
            bounce_rule: BounceRule::Uniform,
            rest_rule: RestRule::VerticalSpeed,
        }
    }
}

/// Evaluated state of one tick-replayed ballistic debris piece at a queried age.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DebrisPiece {
    /// World-space position, meters; once landed, where its final bounce left it.
    pub position: Vec3,
    /// World-space velocity, meters per second; once landed, the velocity left by its final bounce.
    pub velocity: Vec3,
    /// Cumulative tumble angle from the piece's starting orientation, radians.
    pub tumble: f32,
    /// One-based tick (counted from spawn tick 0) of the bounce that brought the piece to rest, if
    /// it has landed. Present on `age <= at` and absent from `age > at`.
    pub landed: Option<u32>,
}

impl DebrisPiece {
    /// Whether the piece is still present at `age` ticks after spawn: always while airborne, and on
    /// the tick it lands; from the next tick onward it is gone.
    #[must_use]
    pub fn is_present(&self, age: u32) -> bool {
        self.landed.is_none_or(|at| age <= at)
    }

    fn save_fields(&self, w: &mut DetWriter) {
        let Self {
            position,
            velocity,
            tumble,
            landed,
        } = *self;
        w.f32(position.x);
        w.f32(position.y);
        w.f32(position.z);
        w.f32(velocity.x);
        w.f32(velocity.y);
        w.f32(velocity.z);
        w.f32(tumble);
        match landed {
            None => w.u8(0),
            Some(at) => {
                w.u8(1);
                w.u32(at);
            }
        }
    }

    fn load_fields(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let position = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
        let velocity = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
        let tumble = r.f32()?;
        let landed = match r.u8()? {
            0 => None,
            1 => Some(r.u32()?),
            other => {
                return Err(DetStateError::bad_value(format_args!(
                    "DebrisPiece::landed tag {other}"
                )));
            }
        };
        Ok(Self {
            position,
            velocity,
            tumble,
            landed,
        })
    }
}

impl StateHash for DebrisPiece {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            position,
            velocity,
            tumble,
            landed,
        } = *self;
        position.hash_into(mix);
        velocity.hash_into(mix);
        tumble.hash_into(mix);
        landed.hash_into(mix);
    }
}

impl DetState for DebrisPiece {
    const STATE_TAG: [u8; 8] = *b"debpiece";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.save_fields(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Self::load_fields(r)
    }
}

/// Draws four deterministic `[0, 1)` floats for piece `index` of entity `id` using SplitMix64.
///
/// The draw order is a pure function of `(id.index, id.generation, index)` with 24-bit mantissa
/// precision (`(z >> 40) as f32 / (1u32 << 24) as f32`). The piece-domain multiplier
/// `0xD1B5_4A32_D192_ED03` is an independently selected odd 64-bit value: multiplication by
/// an odd integer permutes the 64-bit domain, so distinct piece indices do not alias before
/// XOR with the entity key. The SplitMix add/mix constants define that published algorithm;
/// 24 extracted bits fit exactly in f32. These are hash/representation constants, not physics
/// tuning. Hosts needing other draws can map their own velocities with zero spread.
#[must_use]
pub fn debris_draws(id: EntityId, index: u32) -> [f32; 4] {
    let mut state = ((u64::from(id.index) << 32) | u64::from(id.generation))
        ^ u64::from(index)
            .wrapping_add(1)
            .wrapping_mul(0xD1B5_4A32_D192_ED03);
    core::array::from_fn(|_| {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 40) as f32 / (1u32 << 24) as f32
    })
}

/// Replays a burst piece's semi-implicit Euler ticks with checked inputs and bounded work.
///
/// Returns finite output or [`DebrisError`]. Origins, parameters and callback results must be
/// finite; restitution, spread and rest speed must be nonnegative. Normals must be upward and
/// unit length within `limits.normal_tolerance`. Squared speeds and all computed positions must
/// be representable in f32. Overflow is an error even when every input was finite.
///
/// This entry establishes Strict's round-to-nearest, gradual-underflow environment. Callback
/// arithmetic must preserve that environment, use fixed operation order, and avoid fused math.
/// Replay bounds ticks, impacts, and delivered triangle intersections. Geometry-provider traversal
/// and callback cost are additional: a grid may inspect rejected cells before delivering a triangle.
/// Custom providers must bound their own search work. No quadratic continuous-time trajectory is
/// claimed. Querying every age from 1 through L repeats work and
/// costs O(L²); incremental callers should keep stepped chunk state or cache results.
/// The historical endpoint model is opt-in.
pub fn tick_replay_at<F: DebrisFloor + ?Sized>(
    id: EntityId,
    index: u32,
    from: Vec3,
    age: u32,
    params: &DebrisParams,
    floor: &F,
) -> Result<DebrisPiece, DebrisError> {
    tick_replay_at_mode(Mode::Strict, id, index, from, age, params, floor)
}

/// Mode-selecting tick replay. Strict resets the thread's FP controls. Fast assumes the caller
/// already provides round-to-nearest and gradual underflow; equality with Strict is promised
/// only under that precondition, identical builds, and deterministic callbacks.
pub fn tick_replay_at_mode<F: DebrisFloor + ?Sized>(
    mode: Mode,
    id: EntityId,
    index: u32,
    from: Vec3,
    age: u32,
    params: &DebrisParams,
    floor: &F,
) -> Result<DebrisPiece, DebrisError> {
    let _span = tracing::trace_span!("debris_tick_replay", age).entered();
    let _ = mode.enter_step();
    validate_params(from, age, params)?;
    let [a, b, c, start] = debris_draws(id, index);
    let draw = [a * 2.0 - 1.0, b * 2.0 - 1.0, c * 2.0 - 1.0];
    let mut velocity = Vec3::new(
        params.throw.x + params.spread.x * draw[0],
        params.throw.y + params.spread.y * draw[1],
        params.throw.z + params.spread.z * draw[2],
    );
    check_velocity(velocity)?;
    let hz = if params.tick_hz == 0 { 1 } else { params.tick_hz };
    let dt = 1.0 / hz as f32;
    let mut position = from;
    let mut landed = None;
    let mut bounces = 0u32;
    let step = |p: Vec3, v: Vec3, t: f32| Vec3::new(p.x + v.x * t, p.y + v.y * t, p.z + v.z * t);

    for tick in 0..age {
        velocity.x += params.gravity.x * dt;
        velocity.y += params.gravity.y * dt;
        velocity.z += params.gravity.z * dt;
        check_velocity(velocity)?;
        if params.collision == ReplayCollision::LegacyEndpoints {
            let end = step(position, velocity, dt);
            check_vector(end)?;
            let f0 = floor.floor_at(position);
            let f1 = floor.floor_at(end);
            for sample in [f0, f1].into_iter().flatten() {
                validate_sample(sample, params)?;
            }
            let crossing = match (f0, f1) {
                (Some(f0), Some(f1)) if velocity.y <= 0.0 && end.y <= f1.height => {
                    let above = det_max(position.y - f0.height, 0.0);
                    let under = f1.height - end.y;
                    let denom = det_max(above + under, f32::MIN_POSITIVE);
                    if !denom.is_finite() {
                        return Err(DebrisError::Overflow);
                    }
                    Some((above / denom, f1.normal))
                }
                _ => None,
            };
            if let Some((share, n)) = crossing {
                position = step(position, velocity, dt * share);
                velocity = params.bounce_rule.apply(velocity, n, params.restitution);
                check_velocity(velocity)?;
                position = step(position, velocity, dt * (1.0 - share));
                bounces = bounces.saturating_add(1);
                if params.rest_rule.is_at_rest(RestContext {
                    velocity,
                    normal: n,
                    bounces,
                    tick: tick + 1,
                    rest_speed: params.rest_speed,
                }) {
                    landed = Some(tick + 1);
                }
            } else {
                position = end;
            }
        } else {
            // Recover using the start's support, before a penetrated endpoint could select a lower deck.
            if let Some(sample) = floor.recovery_floor(position) {
                validate_sample(sample, params)?;
                if position.y < sample.height {
                    position.y = sample.height;
                }
            }
            let mut remaining = dt;
            let mut impacts = 0;
            while remaining > 0.0 {
                let end = step(position, velocity, remaining);
                check_vector(end)?;
                let Some(hit) = floor.sweep(position, end, params.limits.max_triangles)? else {
                    position = end;
                    break;
                };
                validate_sample(
                    DebrisFloorSample {
                        height: hit.position.y,
                        normal: hit.normal,
                    },
                    params,
                )?;
                check_vector(hit.position)?;
                if !hit.fraction.is_finite()
                    || !(0.0..=1.0).contains(&hit.fraction)
                    || velocity.dot(hit.normal) >= 0.0
                {
                    return Err(DebrisError::InvalidInput);
                }
                if impacts >= params.limits.max_impacts_per_tick {
                    return Err(DebrisError::CollisionBudget);
                }
                impacts += 1;
                position = hit.position;
                velocity = params.bounce_rule.apply(velocity, hit.normal, params.restitution);
                check_velocity(velocity)?;
                bounces = bounces.saturating_add(1);
                if params.rest_rule.is_at_rest(RestContext {
                    velocity,
                    normal: hit.normal,
                    bounces,
                    tick: tick + 1,
                    rest_speed: params.rest_speed,
                }) {
                    if let Some(rest) = floor.rest_floor(position.x, position.z, position.y, 0.0) {
                        if !rest.is_finite() {
                            return Err(DebrisError::InvalidInput);
                        }
                        // A rounded contact may query just below its own deck. A point can snap
                        // upward to support, but the rest query cannot replace its swept hit with
                        // a lower deck.
                        if rest >= position.y {
                            position.y = rest;
                        }
                    }
                    landed = Some(tick + 1);
                    break;
                }
                remaining *= 1.0 - hit.fraction;
            }
        }
        check_vector(position)?;
        if landed.is_some() {
            break;
        }
    }
    let flown = landed.unwrap_or(age);
    let tumble = start * core::f32::consts::TAU + params.tumble_rate * flown as f32 * dt;
    if !tumble.is_finite() {
        return Err(DebrisError::Overflow);
    }
    Ok(DebrisPiece {
        position,
        velocity,
        tumble,
        landed,
    })
}

fn check_vector(v: Vec3) -> Result<(), DebrisError> {
    if v.x.is_finite() && v.y.is_finite() && v.z.is_finite() {
        Ok(())
    } else {
        Err(DebrisError::Overflow)
    }
}
fn check_velocity(v: Vec3) -> Result<(), DebrisError> {
    check_vector(v)?;
    if v.length_squared().is_finite() {
        Ok(())
    } else {
        Err(DebrisError::Overflow)
    }
}
fn validate_sample(sample: DebrisFloorSample, p: &DebrisParams) -> Result<(), DebrisError> {
    let n2 = sample.normal.length_squared();
    if !sample.height.is_finite()
        || !n2.is_finite()
        || sample.normal.y <= 0.0
        || (n2 - 1.0).abs() > p.limits.normal_tolerance
    {
        Err(DebrisError::InvalidInput)
    } else {
        Ok(())
    }
}
fn validate_params(from: Vec3, age: u32, p: &DebrisParams) -> Result<(), DebrisError> {
    if age > p.limits.max_ticks {
        return Err(DebrisError::TickBudget);
    }
    if [from, p.throw, p.spread, p.gravity]
        .into_iter()
        .any(|v| check_vector(v).is_err())
        || !p.tumble_rate.is_finite()
        || !p.restitution.is_finite()
        || p.restitution < 0.0
        || !p.rest_speed.is_finite()
        || p.rest_speed < 0.0
        || p.spread.x < 0.0
        || p.spread.y < 0.0
        || p.spread.z < 0.0
        || !p.limits.normal_tolerance.is_finite()
        || !(0.0..1.0).contains(&p.limits.normal_tolerance)
        || (p.collision == ReplayCollision::Swept && p.tick_hz == 0)
    {
        return Err(DebrisError::InvalidInput);
    }
    if let RestRule::EnergyThreshold { min_energy } = p.rest_rule
        && (!min_energy.is_finite() || min_energy < 0.0)
    {
        return Err(DebrisError::InvalidInput);
    }
    if let BounceRule::Split { tangential } = p.bounce_rule
        && (!tangential.is_finite() || tangential < 0.0)
    {
        return Err(DebrisError::InvalidInput);
    }
    Ok(())
}

/// Saved descriptor of one tick-replayed debris burst stored in [`DebrisState`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DebrisBurst {
    /// Entity id seeding [`debris_draws`] for every piece in the burst.
    pub id: EntityId,
    /// World-space launch origin, meters.
    pub origin: Vec3,
    /// Number of pieces in this burst (`0..piece_count`).
    pub piece_count: u32,
    /// Simulation tick when the burst was spawned.
    pub spawn_tick: u64,
    /// Lifetime ceiling in ticks; the burst is pruned once `tick - spawn_tick >= max_age`.
    pub max_age: u32,
}

impl DebrisBurst {
    fn save_fields(&self, w: &mut DetWriter) {
        let Self {
            id,
            origin,
            piece_count,
            spawn_tick,
            max_age,
        } = *self;
        w.u32(id.index);
        w.u32(id.generation);
        w.f32(origin.x);
        w.f32(origin.y);
        w.f32(origin.z);
        w.u32(piece_count);
        w.u64(spawn_tick);
        w.u32(max_age);
    }

    fn load_fields(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let id = EntityId {
            index: r.u32()?,
            generation: r.u32()?,
        };
        let origin = Vec3::new(r.f32()?, r.f32()?, r.f32()?);
        let piece_count = r.u32()?;
        let spawn_tick = r.u64()?;
        let max_age = r.u32()?;
        Ok(Self {
            id,
            origin,
            piece_count,
            spawn_tick,
            max_age,
        })
    }
}

impl StateHash for DebrisBurst {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            id,
            origin,
            piece_count,
            spawn_tick,
            max_age,
        } = *self;
        id.index.hash_into(mix);
        id.generation.hash_into(mix);
        origin.hash_into(mix);
        piece_count.hash_into(mix);
        spawn_tick.hash_into(mix);
        max_age.hash_into(mix);
    }
}

impl DetState for DebrisBurst {
    const STATE_TAG: [u8; 8] = *b"debburst";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.save_fields(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Self::load_fields(r)
    }
}

/// Optional persistent state container for hosts that track active tick-replayed debris bursts across
/// ticks.
///
/// Bursts are stored sorted in ascending [`EntityId`] order with no hash containers, and every
/// query (`piece_at`, `evaluate_all`) is read-only (`&self`), so asking for debris never mutates
/// simulation state or hashes. Implements [`DetState`] (`Snapshot`) and [`StateHash`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DebrisState {
    tick: u64,
    bursts: Vec<DebrisBurst>,
}

impl DebrisState {
    /// Creates an empty state at tick 0.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tick: 0,
            bursts: Vec::new(),
        }
    }

    /// Current simulation tick.
    #[must_use]
    pub const fn tick(&self) -> u64 {
        self.tick
    }

    /// Active bursts in ascending [`EntityId`] order.
    #[must_use]
    pub fn bursts(&self) -> &[DebrisBurst] {
        &self.bursts
    }

    /// Registers a burst at the current tick.
    ///
    /// If `max_age == 0`, the burst is already expired and nothing is stored. If a burst with `id`
    /// already exists, it is replaced in place.
    pub fn spawn(&mut self, id: EntityId, origin: Vec3, piece_count: u32, max_age: u32) {
        if max_age == 0 {
            return;
        }
        let burst = DebrisBurst {
            id,
            origin,
            piece_count,
            spawn_tick: self.tick,
            max_age,
        };
        match self.bursts.binary_search_by_key(&id, |b| b.id) {
            Ok(i) => self.bursts[i] = burst,
            Err(i) => self.bursts.insert(i, burst),
        }
    }

    /// Removes a burst by entity id if present.
    pub fn remove(&mut self, id: EntityId) -> Option<DebrisBurst> {
        self.bursts
            .binary_search_by_key(&id, |b| b.id)
            .ok()
            .map(|i| self.bursts.remove(i))
    }

    /// Advances the tick counter by one and prunes bursts whose age reached `max_age`.
    pub fn advance(&mut self, mode: Mode) {
        let _ = mode.enter_step();
        self.tick = self.tick.saturating_add(1);
        let now = self.tick;
        self.bursts
            .retain(|b| now.saturating_sub(b.spawn_tick) < u64::from(b.max_age));
    }

    /// Evaluates one piece of burst `id` at the current tick, returning `None` if the burst is not
    /// active, `index >= piece_count`, or the piece has already vanished after landing.
    pub fn piece_at<F: DebrisFloor + ?Sized>(
        &self,
        id: EntityId,
        index: u32,
        params: &DebrisParams,
        floor: &F,
    ) -> Result<Option<DebrisPiece>, DebrisError> {
        let Ok(i) = self.bursts.binary_search_by_key(&id, |b| b.id) else {
            return Ok(None);
        };
        let burst = self.bursts[i];
        if index >= burst.piece_count {
            return Ok(None);
        }
        let age_u64 = self.tick.saturating_sub(burst.spawn_tick);
        if age_u64 >= u64::from(burst.max_age) {
            return Ok(None);
        }
        let age = age_u64 as u32;
        let piece = tick_replay_at(burst.id, index, burst.origin, age, params, floor)?;
        Ok(piece.is_present(age).then_some(piece))
    }

    /// Evaluates every currently present piece across all active bursts in ascending
    /// `(EntityId, piece_index)` order.
    pub fn evaluate_all<F: DebrisFloor + ?Sized>(
        &self,
        mode: Mode,
        params: &DebrisParams,
        floor: &F,
    ) -> Result<Vec<(EntityId, u32, DebrisPiece)>, DebrisError> {
        let _span = tracing::trace_span!("debris_evaluate_all", bursts = self.bursts.len()).entered();
        let _ = mode.enter_step();
        let mut out = Vec::new();
        for burst in &self.bursts {
            let age_u64 = self.tick.saturating_sub(burst.spawn_tick);
            if age_u64 >= u64::from(burst.max_age) {
                continue;
            }
            let age = age_u64 as u32;
            for index in 0..burst.piece_count {
                let piece = tick_replay_at_mode(mode, burst.id, index, burst.origin, age, params, floor)?;
                if piece.is_present(age) {
                    out.push((burst.id, index, piece));
                }
            }
        }
        Ok(out)
    }
}

impl StateHash for DebrisState {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { tick, bursts } = self;
        tick.hash_into(mix);
        bursts.hash_into(mix);
    }
}

impl DetState for DebrisState {
    const STATE_TAG: [u8; 8] = *b"debris\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let Self { tick, bursts } = self;
        w.u64(*tick);
        w.seq(bursts, |w, b| b.save_fields(w));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let tick = r.u64()?;
        let bursts = r.seq(DebrisBurst::load_fields)?;
        let mut prev: Option<EntityId> = None;
        for b in &bursts {
            if let Some(p) = prev
                && b.id <= p
            {
                return Err(DetStateError::bad_value(
                    "debris bursts must be strictly ascending by EntityId",
                ));
            }
            if b.spawn_tick > tick {
                return Err(DetStateError::bad_value(
                    "debris burst spawn_tick exceeds current tick",
                ));
            }
            prev = Some(b.id);
        }
        Ok(Self { tick, bursts })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{DetReadLimits, DetReader, DetWriter};

    fn dummy_bounce(v: Vec3, _n: Vec3, _k: f32) -> Vec3 {
        v
    }

    fn dummy_rest(_ctx: RestContext) -> bool {
        true
    }

    #[test]
    fn rules_support_debug_and_partial_eq() {
        assert_eq!(BounceRule::Uniform, BounceRule::default());
        assert_eq!(BounceRule::Custom(dummy_bounce), BounceRule::Custom(dummy_bounce));
        assert_ne!(BounceRule::Uniform, BounceRule::Split { tangential: 0.8 });
        assert!(format!("{:?}", BounceRule::Custom(dummy_bounce)).contains("Custom"));

        assert_eq!(RestRule::VerticalSpeed, RestRule::default());
        assert_eq!(RestRule::Custom(dummy_rest), RestRule::Custom(dummy_rest));
        assert_ne!(
            RestRule::BounceCount { max_bounces: 1 },
            RestRule::EnergyThreshold { min_energy: 0.1 }
        );
        assert!(format!("{:?}", RestRule::Custom(dummy_rest)).contains("Custom"));
    }

    #[test]
    fn debris_state_spawn_replace_remove_and_validation() {
        let mut s = DebrisState::new();
        let a = EntityId {
            index: 10,
            generation: 1,
        };
        let b = EntityId {
            index: 2,
            generation: 0,
        };
        s.spawn(a, Vec3::ZERO, 4, 0);
        assert!(s.bursts().is_empty(), "max_age 0 spawns nothing");
        s.spawn(a, Vec3::new(1.0, 2.0, 3.0), 4, 50);
        s.spawn(b, Vec3::new(4.0, 5.0, 6.0), 3, 50);
        assert_eq!(s.bursts()[0].id, b);
        assert_eq!(s.bursts()[1].id, a);
        // Replace existing burst in place.
        s.spawn(a, Vec3::new(9.0, 8.0, 7.0), 6, 80);
        assert_eq!(s.bursts().len(), 2);
        assert_eq!(s.bursts()[1].piece_count, 6);
        assert!(s.remove(b).is_some());
        assert!(s.remove(b).is_none());
        assert_eq!(s.bursts().len(), 1);

        // Out-of-order bursts rejected by DetState::load.
        let mut w = DetWriter::new();
        w.u64(10);
        w.u32(2);
        DebrisBurst {
            id: a,
            origin: Vec3::ZERO,
            piece_count: 1,
            spawn_tick: 5,
            max_age: 20,
        }
        .save_fields(&mut w);
        DebrisBurst {
            id: b,
            origin: Vec3::ZERO,
            piece_count: 1,
            spawn_tick: 5,
            max_age: 20,
        }
        .save_fields(&mut w);
        let bytes = w.into_bytes().expect("writer");
        let mut r = DetReader::new(&bytes, DetReadLimits::DEFAULT).expect("reader");
        assert!(matches!(
            DebrisState::load(&mut r),
            Err(DetStateError::BadValue { .. })
        ));

        // Future spawn_tick rejected by DetState::load.
        let mut w2 = DetWriter::new();
        w2.u64(4);
        w2.u32(1);
        DebrisBurst {
            id: b,
            origin: Vec3::ZERO,
            piece_count: 1,
            spawn_tick: 5,
            max_age: 20,
        }
        .save_fields(&mut w2);
        let bytes2 = w2.into_bytes().expect("writer");
        let mut r2 = DetReader::new(&bytes2, DetReadLimits::DEFAULT).expect("reader");
        assert!(matches!(
            DebrisState::load(&mut r2),
            Err(DetStateError::BadValue { .. })
        ));

        // Invalid DebrisPiece::landed tag rejected.
        let mut w3 = DetWriter::new();
        for _ in 0..7 {
            w3.f32(0.0);
        }
        w3.u8(2);
        let bytes3 = w3.into_bytes().expect("writer");
        let mut r3 = DetReader::new(&bytes3, DetReadLimits::DEFAULT).expect("reader");
        assert!(matches!(
            DebrisPiece::load(&mut r3),
            Err(DetStateError::BadValue { .. })
        ));
    }
}
