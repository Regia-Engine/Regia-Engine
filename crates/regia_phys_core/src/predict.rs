// SPDX-License-Identifier: MPL-2.0
//! Client-side prediction with rewind for a [`World`] (ADR-14720).
//!
//! A [`Predictor`] wraps the fixed-step loop of a predicting peer. Every [`Predictor::step`] applies
//! that tick's [`WorldCommand`]s, steps the world, and records the pose and velocities of the tracked
//! bodies; on its schedule it also saves a checkpoint of the whole world. When an authoritative state
//! for a past tick arrives, [`Predictor::reconcile`] compares it with what was predicted for that tick:
//!
//! - every error under its threshold: nothing moves, the report is [`ReconcileReport::Within`];
//! - otherwise the world is restored to the newest checkpoint at or before the tick, stepped forward
//!   with the stored commands to the tick, overwritten with the authority there, and stepped forward
//!   again to the present while the history is re-recorded ([`ReconcileReport::Resimulated`]);
//! - a tick older than the history is [`ReconcileReport::TooOld`]; a tick after the present is an
//!   error;
//! - when the rewind would push the steps run since the last [`Predictor::step`] past
//!   [`PredictionSettings::max_resim_ticks_per_frame`], the error at the tick is applied to the present
//!   state instead and the history restarts ([`ReconcileReport::BudgetExceeded`]).
//!
//! Time: "the state at tick `N`" is the world after `N` steps ([`World::step_count`] is `N`). The
//! commands stored for tick `N` are the ones applied before the step from `N` to `N + 1`.
//!
//! Events produced while re-simulating are not live: they already happened (or did not) when the
//! ticks first ran. The continuous-collision hits and sensor crossings of re-simulated steps go to
//! [`Predictor::replayed_events`] for a host that wants to reconcile its own effects. Contact
//! begin/end, sleep and wake events are not exposed per step by [`World`] yet, so a re-simulation
//! drops them; nothing about them reaches the host twice.
//!
//! Everything here is plain Rust on the deterministic path: comparisons use squared lengths, and the
//! orientation error is the squared vector part of the relative rotation against a precomputed
//! squared half-angle sine (no inverse trigonometry per body, and exact for an exact prediction);
//! the reported angles and lengths go through [`PinnedLibm`], and per-body threshold overrides are
//! kept sorted by [`BodyId`].
//!
//! Once its buffers have grown (the first window of ticks), a step allocates nothing beyond what
//! [`World::step`] itself allocates, provided the tick's commands own no heap data (a
//! [`WorldCommand::CreateBody`] clones its definition into the store).

use core::fmt;
use std::collections::BTreeMap;

use crate::body::BodyType;
use crate::ccd::{ContinuousHitEvent, ContinuousSensorHit};
use crate::det_math::{DetMath, PinnedLibm};
use crate::float::{det_max, det_min};
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::state::{self, DetStateError};
use crate::world::{BodyId, World};
use crate::world_snapshot::WorldCommand;

/// Pose and velocities of one body at one tick: what a [`Predictor`] records and what an
/// authority sends.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyState {
    /// Body origin in world space (the transform's translation), meters.
    pub position: Vec3,
    /// Body orientation (unit quaternion).
    pub rotation: Quaternion,
    /// Linear velocity of the center of mass, meters per second.
    pub linear_velocity: Vec3,
    /// Angular velocity, radians per second.
    pub angular_velocity: Vec3,
}

impl BodyState {
    /// The state of rest at the origin with identity orientation.
    pub const ZERO: Self = Self {
        position: Vec3::ZERO,
        rotation: Quaternion::IDENTITY,
        linear_velocity: Vec3::ZERO,
        angular_velocity: Vec3::ZERO,
    };

    /// Read body `id` from `world`. A dead id reads whatever its slot holds; check
    /// [`World::is_alive`] first.
    pub fn read(world: &World, id: BodyId) -> Self {
        Self {
            position: world.position(id),
            rotation: world.rotation(id),
            linear_velocity: world.linear_velocity(id),
            angular_velocity: world.angular_velocity(id),
        }
    }

    /// The pose as a [`Transform`].
    pub fn transform(&self) -> Transform {
        Transform::new(self.position, self.rotation)
    }

    /// Bit-for-bit equality (`-0.0` differs from `0.0`, a NaN equals the same NaN).
    pub fn bits_eq(&self, other: &Self) -> bool {
        vec_bits_eq(self.position, other.position)
            && vec_bits_eq(self.rotation.v, other.rotation.v)
            && self.rotation.s.to_bits() == other.rotation.s.to_bits()
            && vec_bits_eq(self.linear_velocity, other.linear_velocity)
            && vec_bits_eq(self.angular_velocity, other.angular_velocity)
    }
}

impl Default for BodyState {
    fn default() -> Self {
        Self::ZERO
    }
}

fn vec_bits_eq(a: Vec3, b: Vec3) -> bool {
    a.x.to_bits() == b.x.to_bits() && a.y.to_bits() == b.y.to_bits() && a.z.to_bits() == b.z.to_bits()
}

fn transform_bits_eq(a: Transform, b: Transform) -> bool {
    vec_bits_eq(a.p, b.p) && vec_bits_eq(a.q.v, b.q.v) && a.q.s.to_bits() == b.q.s.to_bits()
}

/// Write `state` onto body `id`: wake it, set its transform, then its velocities. The one write path
/// the [`Predictor`] uses for an authority, so a host or test that injects the same state the same
/// way reproduces the result bit for bit. A dead id is ignored. Static bodies take the pose only.
pub fn apply_body_state(world: &mut World, id: BodyId, state: &BodyState) {
    if !world.is_alive(id) {
        return;
    }
    world.wake_body(id);
    world.set_body_transform(id, state.transform(), true);
    world.set_linear_velocity(id, state.linear_velocity);
    world.set_angular_velocity(id, state.angular_velocity);
}

/// The errors past which a predicted body counts as wrong.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ErrorThresholds {
    /// Largest accepted position error, meters.
    pub position: f32,
    /// Largest accepted orientation error, radians (the angle of the relative rotation).
    pub rotation: f32,
    /// Largest accepted linear velocity error, meters per second.
    pub linear_velocity: f32,
    /// Largest accepted angular velocity error, radians per second.
    pub angular_velocity: f32,
}

impl ErrorThresholds {
    /// The defaults: 1 cm, 0.01 rad, 5 cm/s, 0.05 rad/s.
    pub const DEFAULT: Self = Self {
        position: 0.01,
        rotation: 0.01,
        linear_velocity: 0.05,
        angular_velocity: 0.05,
    };

    fn is_valid(&self) -> bool {
        [
            self.position,
            self.rotation,
            self.linear_velocity,
            self.angular_velocity,
        ]
        .iter()
        .all(|v| v.is_finite() && *v >= 0.0)
    }
}

impl Default for ErrorThresholds {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Per-body [`ErrorThresholds`], kept sorted by [`BodyId`] so lookups are binary searches and every
/// walk is in id order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThresholdOverrides {
    entries: Vec<(BodyId, ErrorThresholds)>,
}

impl ThresholdOverrides {
    /// No overrides.
    pub const fn new() -> Self {
        Self { entries: Vec::new() }
    }

    /// Set the thresholds of body `id`, replacing an earlier override.
    pub fn set(&mut self, id: BodyId, thresholds: ErrorThresholds) {
        match self.entries.binary_search_by(|(k, _)| k.cmp(&id)) {
            Ok(i) => self.entries[i].1 = thresholds,
            Err(i) => self.entries.insert(i, (id, thresholds)),
        }
    }

    /// Drop the override of body `id`; `true` if there was one.
    pub fn remove(&mut self, id: BodyId) -> bool {
        match self.entries.binary_search_by(|(k, _)| k.cmp(&id)) {
            Ok(i) => {
                self.entries.remove(i);
                true
            }
            Err(_) => false,
        }
    }

    /// The override of body `id`, if any.
    pub fn get(&self, id: BodyId) -> Option<&ErrorThresholds> {
        self.entries
            .binary_search_by(|(k, _)| k.cmp(&id))
            .ok()
            .map(|i| &self.entries[i].1)
    }

    /// Every override, in id order.
    pub fn entries(&self) -> &[(BodyId, ErrorThresholds)] {
        &self.entries
    }
}

/// Prediction level of detail for a tracked body or physics island (ADR-16727).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum PredictionTier {
    /// Full checkpoint rewind and deterministic re-simulation of the island.
    #[default]
    Near,
    /// No rewind: carry the authority delta onto the present state and blend the discontinuity
    /// visually through a display smoother.
    Mid,
    /// No rewind: linearly extrapolate the authoritative state forward to the present tick
    /// (clamped to [`TieredPredictionConfig::max_extrapolate_ticks`]).
    Far,
}

impl PredictionTier {
    /// Stable lowercase name for logs and the agent protocol.
    pub const fn name(self) -> &'static str {
        match self {
            PredictionTier::Near => "near",
            PredictionTier::Mid => "mid",
            PredictionTier::Far => "far",
        }
    }
}

/// Distance-tiered prediction settings (ADR-16727).
///
/// Off by default (`enabled: false`): whole-world rewind remains the default until enabled.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TieredPredictionConfig {
    /// Master switch. `false` (default) disables tiered prediction and runs whole-world rewind.
    pub enabled: bool,
    /// Maximum distance (meters) from the nearest focus point for an island to stay in
    /// [`PredictionTier::Near`]. Default: `30.0`.
    pub near_radius_m: f32,
    /// Maximum distance (meters) from the nearest focus point for an island to stay in
    /// [`PredictionTier::Mid`]. Islands beyond this fall into [`PredictionTier::Far`]. Must be
    /// `>= near_radius_m`. Default: `100.0`.
    pub mid_radius_m: f32,
    /// Outward hysteresis margin (meters) applied when moving from a closer tier to a farther tier
    /// so islands on a boundary do not thrash. Default: `2.0`.
    pub hysteresis_m: f32,
    /// Maximum ticks a [`PredictionTier::Far`] body may be linearly extrapolated from an
    /// authoritative state to the present tick. Default: `16`.
    pub max_extrapolate_ticks: u32,
    /// Whether [`PredictionTier::Far`] linear extrapolation adds world gravity (`p + v*t + 0.5*g*t²`,
    /// `v + g*t`) for dynamic bodies. `false` (default) uses constant linear and angular velocity.
    pub extrapolate_with_gravity: bool,
    /// Blend duration multiplier for [`PredictionTier::Mid`] snap-and-blend corrections relative to
    /// the display smoother's base `blend_seconds`. Must be finite and `> 0.0`. Default: `1.0`.
    pub mid_blend_scale: f32,
}

impl Default for TieredPredictionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            near_radius_m: 30.0,
            mid_radius_m: 100.0,
            hysteresis_m: 2.0,
            max_extrapolate_ticks: 16,
            extrapolate_with_gravity: false,
            mid_blend_scale: 1.0,
        }
    }
}

impl TieredPredictionConfig {
    /// Validate every numeric field.
    pub fn validate(&self) -> Result<(), PredictError> {
        if !(self.near_radius_m.is_finite() && self.near_radius_m >= 0.0) {
            return Err(PredictError::InvalidSettings(
                "tiered.near_radius_m must be finite and not negative",
            ));
        }
        if !(self.mid_radius_m.is_finite() && self.mid_radius_m >= self.near_radius_m) {
            return Err(PredictError::InvalidSettings(
                "tiered.mid_radius_m must be finite and >= near_radius_m",
            ));
        }
        if !(self.hysteresis_m.is_finite() && self.hysteresis_m >= 0.0) {
            return Err(PredictError::InvalidSettings(
                "tiered.hysteresis_m must be finite and not negative",
            ));
        }
        if !(self.mid_blend_scale.is_finite() && self.mid_blend_scale > 0.0) {
            return Err(PredictError::InvalidSettings(
                "tiered.mid_blend_scale must be finite and positive",
            ));
        }
        Ok(())
    }
}

/// Pure deterministic kinematic extrapolation of `state` forward by `dt` seconds (ADR-16727).
///
/// Uses exact exponential-map quaternion integration through [`PinnedLibm`] so multi-tick spin
/// extrapolates without small-angle drift. When `gravity` is `Some(g)`, adds `0.5 * g * dt²` to
/// position and `g * dt` to linear velocity.
pub fn extrapolate_body_state(state: &BodyState, dt: f32, gravity: Option<Vec3>) -> BodyState {
    if !(dt.is_finite() && dt > 0.0) {
        return *state;
    }
    let (position, linear_velocity) = match gravity {
        Some(g) => (
            state.position + state.linear_velocity.scale(dt) + g.scale(0.5 * dt * dt),
            state.linear_velocity + g.scale(dt),
        ),
        None => (
            state.position + state.linear_velocity.scale(dt),
            state.linear_velocity,
        ),
    };
    let w_dt = state.angular_velocity.scale(dt);
    let theta_sq = w_dt.length_squared();
    let rotation = if theta_sq > 1.0e-12 {
        let theta = DetMath::sqrt(&PinnedLibm, theta_sq);
        let half = 0.5 * theta;
        let sin_half = DetMath::sin(&PinnedLibm, half);
        let cos_half = DetMath::cos(&PinnedLibm, half);
        let dq = Quaternion::new(w_dt.scale(sin_half / theta), cos_half);
        dq.mul_quat(state.rotation).normalize()
    } else if theta_sq > 0.0 {
        state.rotation.integrate(w_dt)
    } else {
        state.rotation
    };
    BodyState {
        position,
        rotation,
        linear_velocity,
        angular_velocity: state.angular_velocity,
    }
}

/// How a [`Predictor`] keeps history and decides to rewind.
#[derive(Clone, Debug, PartialEq)]
pub struct PredictionSettings {
    /// Fixed step, seconds, passed to [`World::step`].
    pub dt: f32,
    /// Ticks of history kept: an authority for a tick older than `present - window_ticks` is
    /// [`ReconcileReport::TooOld`]. At least 1.
    pub window_ticks: u32,
    /// A checkpoint is saved at every tick that is a multiple of this. At least 1 and at most
    /// `window_ticks`. Larger saves memory and save time; a rewind then starts further back.
    pub checkpoint_every: u32,
    /// Most steps the [`Predictor`] re-runs between two [`Predictor::step`] calls. A rewind that would
    /// pass it is [`ReconcileReport::BudgetExceeded`]. At least 1.
    pub max_resim_ticks_per_frame: u32,
    /// Thresholds for bodies without an override.
    pub thresholds: ErrorThresholds,
    /// Per-body thresholds.
    pub overrides: ThresholdOverrides,
    /// Check that re-running the ticks before the authority reproduces the recorded history bit for
    /// bit. A mismatch means the world was changed outside the command store (a host that wrote a
    /// velocity straight into the world between steps). Counted in
    /// [`PredictionStats::history_mismatches`] always; with this set, also a debug assertion.
    /// Defaults to on in debug builds.
    pub strict_check: bool,
    /// Distance-tiered prediction settings (ADR-16727); off by default.
    pub tiered: TieredPredictionConfig,
}

impl Default for PredictionSettings {
    fn default() -> Self {
        Self {
            dt: 1.0 / 60.0,
            window_ticks: 32,
            checkpoint_every: 1,
            max_resim_ticks_per_frame: 64,
            thresholds: ErrorThresholds::DEFAULT,
            overrides: ThresholdOverrides::new(),
            strict_check: cfg!(debug_assertions),
            tiered: TieredPredictionConfig::default(),
        }
    }
}

impl PredictionSettings {
    /// Check the ranges documented on each field.
    pub fn validate(&self) -> Result<(), PredictError> {
        if !(self.dt.is_finite() && self.dt > 0.0) {
            return Err(PredictError::InvalidSettings("dt must be finite and positive"));
        }
        if self.window_ticks == 0 {
            return Err(PredictError::InvalidSettings("window_ticks must be at least 1"));
        }
        if self.checkpoint_every == 0 || self.checkpoint_every > self.window_ticks {
            return Err(PredictError::InvalidSettings(
                "checkpoint_every must be between 1 and window_ticks",
            ));
        }
        if self.max_resim_ticks_per_frame == 0 {
            return Err(PredictError::InvalidSettings(
                "max_resim_ticks_per_frame must be at least 1",
            ));
        }
        if !self.thresholds.is_valid() || !self.overrides.entries.iter().all(|(_, t)| t.is_valid()) {
            return Err(PredictError::InvalidSettings(
                "thresholds must be finite and not negative",
            ));
        }
        self.tiered.validate()?;
        Ok(())
    }
}

/// The authoritative state for one past tick.
#[derive(Clone, Copy, Debug)]
pub enum Authority<'a> {
    /// The listed bodies' states. Every id must be tracked; tracked bodies not listed are taken as
    /// correct.
    Bodies(&'a [(BodyId, BodyState)]),
    /// A whole-world snapshot ([`World::save_snapshot`]) taken at the tick. Its tracked bodies are
    /// compared; past threshold, the snapshot replaces the world at the tick.
    Snapshot(&'a [u8]),
}

/// The largest errors one reconcile found, over the compared bodies.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ErrorSummary {
    /// Largest position error, meters.
    pub position: f32,
    /// Largest orientation error, radians.
    pub rotation: f32,
    /// Largest linear velocity error, meters per second.
    pub linear_velocity: f32,
    /// Largest angular velocity error, radians per second.
    pub angular_velocity: f32,
    /// The body with the largest position error (the lowest id on a tie); `None` when no body was
    /// compared.
    pub worst_body: Option<BodyId>,
    /// Bodies whose error passed a threshold.
    pub bodies_over: u32,
}

/// What [`Predictor::reconcile`] did.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReconcileReport {
    /// Every error under its threshold; the world and the history are unchanged.
    Within {
        /// The errors found.
        max_error: ErrorSummary,
    },
    /// The world was rewound to `from_tick`, corrected at the authority's tick, and stepped back to
    /// the present.
    Resimulated {
        /// The checkpoint the rewind restored.
        from_tick: u64,
        /// Steps run (present minus `from_tick`).
        ticks: u64,
        /// The errors found at the authority's tick.
        max_error: ErrorSummary,
        /// Tracked bodies whose present pose changed; see [`Predictor::corrections`].
        bodies_corrected: u32,
    },
    /// The tick is older than the history (or than its oldest checkpoint when a rewind was needed);
    /// nothing changed.
    TooOld {
        /// The authority's tick.
        tick: u64,
        /// The oldest tick that could still be reconciled.
        oldest: u64,
    },
    /// The rewind would pass [`PredictionSettings::max_resim_ticks_per_frame`]: the error at the tick
    /// was applied to the present state instead and the history restarted at the present.
    BudgetExceeded {
        /// Steps the rewind would have run.
        needed_ticks: u64,
        /// The errors found at the authority's tick.
        max_error: ErrorSummary,
        /// Tracked bodies whose present pose changed; see [`Predictor::corrections`].
        bodies_corrected: u32,
    },
    /// Distance-tiered reconciliation ran (ADR-16727): Near islands re-simulated selectively (or
    /// skipped completely when no Near body disagreed), Mid bodies snapped for smooth blending, and
    /// Far bodies linearly extrapolated.
    Tiered {
        /// Checkpoint restored for Near re-simulation, or `None` when rewind was skipped.
        from_tick: Option<u64>,
        /// Subset rewind steps run for Near islands (`0` when rewind was skipped).
        near_ticks: u64,
        /// The errors found at the authority's tick across all compared bodies.
        max_error: ErrorSummary,
        /// Near-tier bodies whose present pose changed through selective re-simulation.
        near_corrected: u32,
        /// Mid-tier bodies whose present pose changed through snap-and-blend.
        mid_snapped: u32,
        /// Far-tier bodies whose present pose changed through linear extrapolation.
        far_extrapolated: u32,
        /// Total tracked bodies whose present pose changed; see [`Predictor::corrections`].
        bodies_corrected: u32,
    },
}

/// A tracked body whose present pose a reconcile changed: hand the pair to a display smoother
/// (`CorrectionSmoother::correct`) so the jump is blended rather than shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BodyCorrection {
    /// The body.
    pub id: BodyId,
    /// Its pose before the reconcile (what was on screen).
    pub shown_before: Transform,
    /// Its pose after the reconcile.
    pub corrected_after: Transform,
    /// Prediction tier that produced this correction (always [`PredictionTier::Near`] when tiered
    /// prediction is off).
    pub tier: PredictionTier,
}

/// An event a re-simulated step produced. It is not live: the host saw the original tick's events (or
/// their absence) when the tick first ran.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ReplayedEvent {
    /// A continuous-collision hit during the step that ended at `tick`.
    ContinuousHit {
        /// The tick the step ended at.
        tick: u64,
        /// The hit.
        event: ContinuousHitEvent,
    },
    /// A sensor crossed by a fast body during the step that ended at `tick`.
    SensorHit {
        /// The tick the step ended at.
        tick: u64,
        /// The crossing.
        hit: ContinuousSensorHit,
    },
}

/// Counters over a [`Predictor`]'s life (reset by [`Predictor::reset_stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PredictionStats {
    /// Calls to [`Predictor::reconcile`] that returned a report.
    pub reconciles: u64,
    /// Reports that were [`ReconcileReport::Within`].
    pub within: u64,
    /// Reports that were [`ReconcileReport::Resimulated`].
    pub resims: u64,
    /// Steps run by re-simulation, summed.
    pub resim_ticks_total: u64,
    /// Reports that were [`ReconcileReport::TooOld`].
    pub too_old: u64,
    /// Reports that were [`ReconcileReport::BudgetExceeded`].
    pub budget_exceeded: u64,
    /// Re-simulated ticks before an authority that did not reproduce the recorded history.
    pub history_mismatches: u64,
    /// Reconciles handled under tiered prediction (ADR-16727).
    pub tiered_reconciles: u64,
    /// Tiered reconciles that ran a Near-only subset re-simulation.
    pub near_resims: u64,
    /// Subset rewind steps run for Near islands, summed.
    pub near_resim_ticks_total: u64,
    /// Tiered reconciles where Mid/Far disagreed without any Near mismatch, skipping rewind.
    pub skipped_whole_world_rewinds: u64,
    /// Mid-tier bodies snapped for smooth blending, summed.
    pub mid_snaps: u64,
    /// Far-tier bodies linearly extrapolated, summed.
    pub far_extrapolations: u64,
    /// Tracked bodies classified as Near on the last classification.
    pub last_near_bodies: u32,
    /// Tracked bodies classified as Mid on the last classification.
    pub last_mid_bodies: u32,
    /// Tracked bodies classified as Far on the last classification.
    pub last_far_bodies: u32,
    /// Solver constraints processed during the last rewind (whole-world or Near-only subset).
    pub last_resim_constraints: u64,
}

/// Why a [`Predictor`] call failed. Each has a stable [`PredictError::code`].
#[derive(Clone, Debug, PartialEq)]
pub enum PredictError {
    /// A setting is out of range. Code `invalid_settings`.
    InvalidSettings(&'static str),
    /// The world's tick is not the one the call expects. Code `tick_mismatch`.
    TickMismatch {
        /// The tick the predictor expected.
        expected: u64,
        /// The tick it was given or found.
        found: u64,
    },
    /// The authority's tick is after the present. Code `future_tick`.
    FutureTick {
        /// The authority's tick.
        tick: u64,
        /// The present tick.
        present: u64,
    },
    /// Nothing has been stepped yet. Code `no_history`.
    NoHistory,
    /// An authority or a tracking list named a body that is not tracked or not alive. Code
    /// `unknown_body`.
    UnknownBody(BodyId),
    /// A [`WorldCommand::Step`] in a tick's commands; the predictor does the stepping. Code
    /// `step_command`.
    StepCommand,
    /// A command, a checkpoint or an authority snapshot failed to apply. Code is the inner error's.
    State(DetStateError),
}

impl PredictError {
    /// The stable machine-readable code.
    pub const fn code(&self) -> &'static str {
        match self {
            PredictError::InvalidSettings(_) => "invalid_settings",
            PredictError::TickMismatch { .. } => "tick_mismatch",
            PredictError::FutureTick { .. } => "future_tick",
            PredictError::NoHistory => "no_history",
            PredictError::UnknownBody(_) => "unknown_body",
            PredictError::StepCommand => "step_command",
            PredictError::State(e) => e.code(),
        }
    }
}

impl fmt::Display for PredictError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PredictError::InvalidSettings(what) => write!(f, "invalid prediction settings: {what}"),
            PredictError::TickMismatch { expected, found } => {
                write!(f, "tick {found}, expected tick {expected}")
            }
            PredictError::FutureTick { tick, present } => {
                write!(f, "authority tick {tick} is after the present tick {present}")
            }
            PredictError::NoHistory => f.write_str("no tick has been predicted yet"),
            PredictError::UnknownBody(id) => write!(f, "body {} is not tracked", id.index()),
            PredictError::StepCommand => f.write_str("a step command in a tick's commands"),
            PredictError::State(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for PredictError {}

impl From<DetStateError> for PredictError {
    fn from(e: DetStateError) -> Self {
        PredictError::State(e)
    }
}

/// Squared thresholds, computed once per settings change.
#[derive(Clone, Copy, Debug)]
struct Limits {
    position_sq: f32,
    linear_sq: f32,
    angular_sq: f32,
    /// `sin²(rotation / 2)`, or infinity for a threshold of π or more: a relative rotation is under
    /// threshold when [`relative_rotation_sq`] is at most this. The sine form keeps its resolution
    /// near zero, where `cos(rotation / 2)` rounds to 1 in `f32` for any threshold under about half
    /// a milliradian.
    rotation_sq: f32,
}

impl Limits {
    fn new(t: &ErrorThresholds) -> Self {
        let rotation_sq = if t.rotation >= core::f32::consts::PI {
            f32::INFINITY
        } else {
            let sin_half = DetMath::sin(&PinnedLibm, t.rotation * 0.5);
            sin_half * sin_half
        };
        Self {
            position_sq: t.position * t.position,
            linear_sq: t.linear_velocity * t.linear_velocity,
            angular_sq: t.angular_velocity * t.angular_velocity,
            rotation_sq,
        }
    }
}

/// One saved world, reusing its buffer.
#[derive(Clone, Debug, Default)]
struct Checkpoint {
    tick: u64,
    valid: bool,
    bytes: Vec<u8>,
}

/// The prediction driver; see the [module docs](self).
#[derive(Debug)]
pub struct Predictor {
    settings: PredictionSettings,
    default_limits: Limits,
    override_limits: Vec<(BodyId, Limits)>,
    tracked: Vec<BodyId>,
    /// Ring slots: `window_ticks + 1`, tick `t` in slot `t % cap`.
    cap: usize,
    started: bool,
    oldest: u64,
    present: u64,
    /// `cap * tracked.len()` states, slot-major.
    states: Vec<BodyState>,
    commands: Vec<Vec<WorldCommand>>,
    checkpoints: Vec<Checkpoint>,
    /// Largest checkpoint written so far; every slot reserves it plus an eighth, so a slot's buffer
    /// grows only when the world's snapshot does.
    largest_checkpoint: usize,
    budget_used: u64,
    stats: PredictionStats,
    last_error: ErrorSummary,
    corrections: Vec<BodyCorrection>,
    replayed: Vec<ReplayedEvent>,
    shown: Vec<Transform>,
    authority: Vec<BodyState>,
    authority_set: Vec<bool>,
    /// Explicit world-space focus points for tiered prediction (ADR-16727).
    focus_positions: Vec<Vec3>,
    /// Bodies whose live positions act as focus points and whose islands are pinned to Near.
    focus_bodies: Vec<BodyId>,
    /// Scratch buffer for combined focus points (reused across calls).
    resolved_focus: Vec<Vec3>,
    /// Last classified tier per tracked body (parallel to `tracked`).
    body_tiers: Vec<PredictionTier>,
    /// Whether `body_tiers` has been initialized at least once since `tracked` changed.
    body_tiers_initialized: bool,
    /// Per-tracked-body mismatch flag filled by `compare` (parallel to `tracked`).
    body_over: Vec<bool>,
    /// Scratch active-body mask for `World::step_body_subset`.
    active_mask: Vec<bool>,
    /// Scratch buffer saving dynamic body states at `present` across a Near-only subset rewind.
    saved_present: Vec<(BodyId, BodyState, bool)>,
    /// Scratch buffer for reading island members.
    island_scratch: Vec<BodyId>,
}

impl Predictor {
    /// A predictor with `settings`, tracking no bodies yet.
    pub fn new(settings: PredictionSettings) -> Result<Self, PredictError> {
        settings.validate()?;
        let cap = settings.window_ticks as usize + 1;
        let mut p = Self {
            default_limits: Limits::new(&settings.thresholds),
            override_limits: Vec::new(),
            settings,
            tracked: Vec::new(),
            cap,
            started: false,
            oldest: 0,
            present: 0,
            states: Vec::new(),
            commands: (0..cap).map(|_| Vec::new()).collect(),
            checkpoints: (0..cap).map(|_| Checkpoint::default()).collect(),
            largest_checkpoint: 0,
            budget_used: 0,
            stats: PredictionStats::default(),
            last_error: ErrorSummary::default(),
            corrections: Vec::new(),
            replayed: Vec::new(),
            shown: Vec::new(),
            authority: Vec::new(),
            authority_set: Vec::new(),
            focus_positions: Vec::new(),
            focus_bodies: Vec::new(),
            resolved_focus: Vec::new(),
            body_tiers: Vec::new(),
            body_tiers_initialized: false,
            body_over: Vec::new(),
            active_mask: Vec::new(),
            saved_present: Vec::new(),
            island_scratch: Vec::new(),
        };
        p.rebuild_limits();
        Ok(p)
    }

    /// The settings.
    pub fn settings(&self) -> &PredictionSettings {
        &self.settings
    }

    /// Replace the settings. A different window or checkpoint cadence restarts the history.
    pub fn set_settings(&mut self, settings: PredictionSettings) -> Result<(), PredictError> {
        settings.validate()?;
        let restart = settings.window_ticks != self.settings.window_ticks
            || settings.checkpoint_every != self.settings.checkpoint_every;
        self.settings = settings;
        self.rebuild_limits();
        if restart {
            self.cap = self.settings.window_ticks as usize + 1;
            self.commands = (0..self.cap).map(|_| Vec::new()).collect();
            self.checkpoints = (0..self.cap).map(|_| Checkpoint::default()).collect();
            self.reset();
        }
        Ok(())
    }

    fn rebuild_limits(&mut self) {
        self.default_limits = Limits::new(&self.settings.thresholds);
        self.override_limits.clear();
        self.override_limits.extend(
            self.settings
                .overrides
                .entries()
                .iter()
                .map(|(id, t)| (*id, Limits::new(t))),
        );
    }

    /// Track exactly `ids` (sorted and deduplicated here). Every id must be alive in `world`. Restarts
    /// the history.
    pub fn track_bodies(&mut self, world: &World, ids: &[BodyId]) -> Result<(), PredictError> {
        if let Some(dead) = ids.iter().find(|id| !world.is_alive(**id)) {
            return Err(PredictError::UnknownBody(*dead));
        }
        self.tracked.clear();
        self.tracked.extend_from_slice(ids);
        self.tracked.sort_unstable();
        self.tracked.dedup();
        self.body_tiers.clear();
        self.body_tiers.resize(self.tracked.len(), PredictionTier::Near);
        self.body_tiers_initialized = false;
        self.reset();
        Ok(())
    }

    /// Track every body alive in `world`, in id order. Restarts the history.
    pub fn track_all(&mut self, world: &World) {
        self.tracked.clear();
        for index in 0..world.body_count() {
            let id = BodyId::from_index(index as u32);
            if world.is_alive(id) {
                self.tracked.push(id);
            }
        }
        self.body_tiers.clear();
        self.body_tiers.resize(self.tracked.len(), PredictionTier::Near);
        self.body_tiers_initialized = false;
        self.reset();
    }

    /// The tracked bodies, in id order.
    pub fn tracked(&self) -> &[BodyId] {
        &self.tracked
    }

    /// Set a single world-space focus position for tiered prediction (ADR-16727).
    pub fn set_focus_position(&mut self, pos: Vec3) {
        self.focus_positions.clear();
        self.focus_positions.push(pos);
    }

    /// Set multiple world-space focus positions for tiered prediction (e.g. split-screen cameras).
    pub fn set_focus_positions(&mut self, points: &[Vec3]) {
        self.focus_positions.clear();
        self.focus_positions.extend_from_slice(points);
    }

    /// Set bodies whose live positions act as focus points and whose islands are pinned to
    /// [`PredictionTier::Near`] (sorted and deduplicated).
    pub fn set_focus_bodies(&mut self, bodies: &[BodyId]) {
        self.focus_bodies.clear();
        self.focus_bodies.extend_from_slice(bodies);
        self.focus_bodies.sort_unstable();
        self.focus_bodies.dedup();
    }

    /// Explicit world-space focus positions.
    pub fn focus_positions(&self) -> &[Vec3] {
        &self.focus_positions
    }

    /// Bodies pinned as focus sources (in id order).
    pub fn focus_bodies(&self) -> &[BodyId] {
        &self.focus_bodies
    }

    /// The last classified [`PredictionTier`] of tracked body `id`, or `None` if `id` is not tracked.
    pub fn body_tier(&self, id: BodyId) -> Option<PredictionTier> {
        let i = self.tracked.binary_search(&id).ok()?;
        self.body_tiers.get(i).copied()
    }

    /// Classify every tracked body into [`PredictionTier::Near`], [`PredictionTier::Mid`] or
    /// [`PredictionTier::Far`] using whole-island distance coherence and hysteresis (ADR-16727).
    ///
    /// When tiered prediction is off, every tracked body is classified as [`PredictionTier::Near`].
    pub fn classify_tiers(&mut self, world: &World) {
        self.classify_tiers_inner(world, None);
    }

    fn classify_tiers_inner(&mut self, world: &World, compare_tick: Option<u64>) {
        self.body_tiers.resize(self.tracked.len(), PredictionTier::Near);
        if !self.settings.tiered.enabled {
            self.body_tiers.fill(PredictionTier::Near);
            self.body_tiers_initialized = true;
            self.stats.last_near_bodies = self.tracked.len() as u32;
            self.stats.last_mid_bodies = 0;
            self.stats.last_far_bodies = 0;
            return;
        }

        // Resolve focus points: explicit world coordinates + live positions of alive focus bodies.
        self.resolved_focus.clear();
        self.resolved_focus.extend_from_slice(&self.focus_positions);
        for &id in &self.focus_bodies {
            if world.is_alive(id) {
                self.resolved_focus.push(world.position(id));
            }
        }
        if self.resolved_focus.is_empty() {
            self.resolved_focus.push(Vec3::ZERO);
        }

        let near_r = self.settings.tiered.near_radius_m;
        let mid_r = self.settings.tiered.mid_radius_m;
        let hyst = self.settings.tiered.hysteresis_m;
        let initialized = self.body_tiers_initialized;
        let tick_base = compare_tick
            .filter(|&t| self.in_history(t))
            .map(|t| self.slot(t) * self.tracked.len());

        // Aggregate per-island (min_dist_sq, pinned_near, prev_closest_tier) in deterministic order.
        let mut island_info: BTreeMap<u32, (f32, bool, PredictionTier)> = BTreeMap::new();
        let mut island_scratch = core::mem::take(&mut self.island_scratch);

        let min_focus_dist_sq = |focus: &[Vec3], pos: Vec3| -> f32 {
            let mut best = f32::INFINITY;
            for &fp in focus {
                best = det_min(best, (pos - fp).length_squared());
            }
            best
        };

        for (i, &id) in self.tracked.iter().enumerate() {
            if !world.is_alive(id) {
                continue;
            }
            let Some(island_id) = world.body_island_id(id) else {
                continue;
            };
            let prev = self.body_tiers[i];
            let entry = island_info
                .entry(island_id)
                .or_insert((f32::INFINITY, false, PredictionTier::Far));
            if prev < entry.2 {
                entry.2 = prev;
            }
            if let Some(base) = tick_base {
                let d_tick = min_focus_dist_sq(&self.resolved_focus, self.states[base + i].position);
                entry.0 = det_min(entry.0, d_tick);
            }
        }

        // Visit every alive member of each referenced island so touching/jointed mates (even
        // untracked ones or focus bodies) contribute to the island's distance and pin status.
        for (&island_id, entry) in &mut island_info {
            world.island_bodies(island_id, &mut island_scratch);
            for &member in &island_scratch {
                if self.focus_bodies.binary_search(&member).is_ok() {
                    entry.1 = true;
                    entry.0 = 0.0;
                } else {
                    let d = min_focus_dist_sq(&self.resolved_focus, world.position(member));
                    entry.0 = det_min(entry.0, d);
                }
            }
        }
        self.island_scratch = island_scratch;

        let pick_tier = |dist_sq: f32, pinned: bool, prev: PredictionTier| -> PredictionTier {
            if pinned {
                return PredictionTier::Near;
            }
            let eff_near = if initialized && prev == PredictionTier::Near {
                near_r + hyst
            } else {
                near_r
            };
            let eff_mid = if initialized && prev <= PredictionTier::Mid {
                mid_r + hyst
            } else {
                mid_r
            };
            if dist_sq <= eff_near * eff_near {
                PredictionTier::Near
            } else if dist_sq <= eff_mid * eff_mid {
                PredictionTier::Mid
            } else {
                PredictionTier::Far
            }
        };

        let mut island_tiers: BTreeMap<u32, PredictionTier> = BTreeMap::new();
        for (&island_id, &(dist_sq, pinned, prev)) in &island_info {
            island_tiers.insert(island_id, pick_tier(dist_sq, pinned, prev));
        }

        let (mut near_count, mut mid_count, mut far_count) = (0u32, 0u32, 0u32);
        for (i, &id) in self.tracked.iter().enumerate() {
            let tier = if !world.is_alive(id) {
                PredictionTier::Near
            } else if let Some(island_id) = world.body_island_id(id) {
                island_tiers
                    .get(&island_id)
                    .copied()
                    .unwrap_or(PredictionTier::Near)
            } else {
                let pinned = self.focus_bodies.binary_search(&id).is_ok();
                let mut d = min_focus_dist_sq(&self.resolved_focus, world.position(id));
                if let Some(base) = tick_base {
                    d = det_min(
                        d,
                        min_focus_dist_sq(&self.resolved_focus, self.states[base + i].position),
                    );
                }
                pick_tier(d, pinned, self.body_tiers[i])
            };
            self.body_tiers[i] = tier;
            match tier {
                PredictionTier::Near => near_count += 1,
                PredictionTier::Mid => mid_count += 1,
                PredictionTier::Far => far_count += 1,
            }
        }
        self.body_tiers_initialized = true;
        self.stats.last_near_bodies = near_count;
        self.stats.last_mid_bodies = mid_count;
        self.stats.last_far_bodies = far_count;
    }

    /// Forget the history (the next [`Predictor::step`] starts it again). Keeps settings, tracking
    /// and stats.
    pub fn reset(&mut self) {
        self.started = false;
        self.oldest = 0;
        self.present = 0;
        self.budget_used = 0;
        for c in &mut self.checkpoints {
            c.valid = false;
        }
        for c in &mut self.commands {
            c.clear();
        }
    }

    /// Zero the counters.
    pub fn reset_stats(&mut self) {
        self.stats = PredictionStats::default();
        self.last_error = ErrorSummary::default();
    }

    /// The counters.
    pub fn stats(&self) -> PredictionStats {
        self.stats
    }

    /// The errors the last report found (zero before any).
    pub fn last_error(&self) -> ErrorSummary {
        self.last_error
    }

    /// The present tick, once a step has run.
    pub fn present(&self) -> Option<u64> {
        self.started.then_some(self.present)
    }

    /// The oldest tick with recorded states, once a step has run.
    pub fn oldest(&self) -> Option<u64> {
        self.started.then_some(self.oldest)
    }

    /// The ticks that hold a checkpoint, oldest first.
    pub fn checkpoint_ticks(&self) -> impl Iterator<Item = u64> + '_ {
        let (lo, hi) = if self.started {
            (self.oldest, self.present + 1)
        } else {
            (0, 0)
        };
        (lo..hi).filter(move |t| self.checkpoint(*t).is_some())
    }

    /// The recorded state of tracked body `id` at `tick`, if both are in the history.
    pub fn recorded(&self, tick: u64, id: BodyId) -> Option<BodyState> {
        let body = self.tracked.binary_search(&id).ok()?;
        self.in_history(tick)
            .then(|| self.states[self.slot(tick) * self.tracked.len() + body])
    }

    /// The bodies the last reconcile moved at the present tick, in id order.
    pub fn corrections(&self) -> &[BodyCorrection] {
        &self.corrections
    }

    /// The events the last reconcile's re-simulated steps produced; not live (see the
    /// [module docs](self)).
    pub fn replayed_events(&self) -> &[ReplayedEvent] {
        &self.replayed
    }

    fn slot(&self, tick: u64) -> usize {
        (tick % self.cap as u64) as usize
    }

    fn in_history(&self, tick: u64) -> bool {
        self.started && tick >= self.oldest && tick <= self.present
    }

    fn checkpoint(&self, tick: u64) -> Option<&Checkpoint> {
        if !self.in_history(tick) {
            return None;
        }
        let c = &self.checkpoints[self.slot(tick)];
        (c.valid && c.tick == tick).then_some(c)
    }

    fn limits_for(&self, id: BodyId) -> Limits {
        match self.override_limits.binary_search_by(|(k, _)| k.cmp(&id)) {
            Ok(i) => self.override_limits[i].1,
            Err(_) => self.default_limits,
        }
    }

    /// Start the history at `world`'s present tick: record it and checkpoint it.
    fn start(&mut self, world: &World) -> Result<(), PredictError> {
        let tick = world.step_count();
        self.reset();
        self.states.resize(self.cap * self.tracked.len(), BodyState::ZERO);
        self.started = true;
        self.oldest = tick;
        self.present = tick;
        self.record(world, tick);
        self.save_checkpoint(world, tick)
    }

    fn record(&mut self, world: &World, tick: u64) {
        let base = self.slot(tick) * self.tracked.len();
        for (i, id) in self.tracked.iter().enumerate() {
            self.states[base + i] = BodyState::read(world, *id);
        }
    }

    /// Re-record `tick` and report whether the recorded states were already bit-equal.
    fn rerecord(&mut self, world: &World, tick: u64) -> bool {
        let base = self.slot(tick) * self.tracked.len();
        let mut same = true;
        for (i, id) in self.tracked.iter().enumerate() {
            let now = BodyState::read(world, *id);
            same &= now.bits_eq(&self.states[base + i]);
            self.states[base + i] = now;
        }
        same
    }

    fn save_checkpoint(&mut self, world: &World, tick: u64) -> Result<(), PredictError> {
        let slot = self.slot(tick);
        let room = self.largest_checkpoint + self.largest_checkpoint / 8;
        let c = &mut self.checkpoints[slot];
        c.valid = false;
        c.bytes.clear();
        c.bytes.reserve(room);
        snapshot_into(world, tick, &mut c.bytes)?;
        c.tick = tick;
        c.valid = true;
        self.largest_checkpoint = self.largest_checkpoint.max(c.bytes.len());
        Ok(())
    }

    fn checkpoint_due(&self, tick: u64) -> bool {
        tick.is_multiple_of(u64::from(self.settings.checkpoint_every))
    }

    fn store_commands(&mut self, tick: u64, commands: &[WorldCommand]) {
        let slot = self.slot(tick);
        let store = &mut self.commands[slot];
        store.clear();
        store.extend(commands.iter().cloned());
    }

    /// Predict one tick: `world` must be at `tick` (its [`World::step_count`]), and, once the history
    /// has started, `tick` must be the predictor's present. Applies `commands`, steps, records the
    /// tracked bodies and saves a checkpoint when due. Resets the per-frame re-simulation budget.
    ///
    /// A command that fails leaves the world partly changed and the history restarted at the next
    /// step.
    pub fn step(
        &mut self,
        world: &mut World,
        tick: u64,
        commands: &[WorldCommand],
    ) -> Result<(), PredictError> {
        let _span = tracing::trace_span!("phys_predict_step", tick).entered();
        let now = world.step_count();
        if tick != now {
            return Err(PredictError::TickMismatch {
                expected: now,
                found: tick,
            });
        }
        if commands.iter().any(|c| matches!(c, WorldCommand::Step { .. })) {
            return Err(PredictError::StepCommand);
        }
        if !self.started {
            self.start(world)?;
        } else if self.present != tick {
            return Err(PredictError::TickMismatch {
                expected: self.present,
                found: tick,
            });
        }
        self.budget_used = 0;
        self.store_commands(tick, commands);
        for command in commands {
            if let Err(e) = command.apply(world) {
                self.reset();
                return Err(e.into());
            }
        }
        world.step(self.settings.dt);
        self.advance(world, tick + 1)
    }

    /// The world just reached `tick` (one past the old present): slide the window, record, checkpoint.
    fn advance(&mut self, world: &World, tick: u64) -> Result<(), PredictError> {
        self.present = tick;
        let window = u64::from(self.settings.window_ticks);
        if tick - self.oldest > window {
            self.oldest = tick - window;
        }
        self.record(world, tick);
        let slot = self.slot(tick);
        self.checkpoints[slot].valid = false;
        if self.checkpoint_due(tick) {
            self.save_checkpoint(world, tick)?;
        }
        Ok(())
    }

    /// Compare an authoritative state for `tick` with the prediction and correct the world when it is
    /// past threshold; see the [module docs](self). `world` must be at the predictor's present.
    ///
    /// A re-simulation that fails part-way (a stored command that no longer applies after the
    /// authority, say one naming a body the authority's snapshot does not have) skips what failed and
    /// still steps the world back to the present; the history then restarts at the next
    /// [`Predictor::step`] and the first error is returned.
    pub fn reconcile(
        &mut self,
        world: &mut World,
        tick: u64,
        authority: Authority<'_>,
    ) -> Result<ReconcileReport, PredictError> {
        let _span = tracing::trace_span!("phys_predict_reconcile", tick).entered();
        self.corrections.clear();
        self.replayed.clear();
        if !self.started {
            return Err(PredictError::NoHistory);
        }
        let present = self.present;
        if world.step_count() != present {
            return Err(PredictError::TickMismatch {
                expected: present,
                found: world.step_count(),
            });
        }
        if tick > present {
            return Err(PredictError::FutureTick { tick, present });
        }
        if tick < self.oldest {
            return Ok(self.too_old(tick, self.oldest));
        }

        // The authority's tracked-body states, decoded once.
        let whole_world = match authority {
            Authority::Bodies(bodies) => {
                self.load_bodies(bodies)?;
                false
            }
            Authority::Snapshot(bytes) => {
                let (snap_tick, snap): (u64, World) = state::restore(bytes)?;
                if snap_tick != tick {
                    return Err(PredictError::TickMismatch {
                        expected: tick,
                        found: snap_tick,
                    });
                }
                self.load_world(&snap);
                true
            }
        };

        let summary = self.compare(tick);
        self.last_error = summary;
        if summary.bodies_over == 0 {
            self.stats.reconciles += 1;
            self.stats.within += 1;
            return Ok(ReconcileReport::Within { max_error: summary });
        }

        if self.settings.tiered.enabled {
            return self.reconcile_tiered(world, tick, summary);
        }

        let Some(from) = (self.oldest..=tick).rev().find(|t| self.checkpoint(*t).is_some()) else {
            let oldest = self.checkpoint_ticks().next().unwrap_or(present);
            return Ok(self.too_old(tick, oldest));
        };
        let needed = present - from;
        if self.budget_used + needed > u64::from(self.settings.max_resim_ticks_per_frame) {
            return self.snap_present(world, tick, needed, summary);
        }

        self.capture_shown(world);
        self.resimulate(world, from, tick, authority, whole_world)?;
        let corrected = self.collect_corrections(world, false);
        self.budget_used += needed;
        self.stats.reconciles += 1;
        self.stats.resims += 1;
        self.stats.resim_ticks_total += needed;
        Ok(ReconcileReport::Resimulated {
            from_tick: from,
            ticks: needed,
            max_error: summary,
            bodies_corrected: corrected,
        })
    }

    fn too_old(&mut self, tick: u64, oldest: u64) -> ReconcileReport {
        self.stats.reconciles += 1;
        self.stats.too_old += 1;
        ReconcileReport::TooOld { tick, oldest }
    }

    fn load_bodies(&mut self, bodies: &[(BodyId, BodyState)]) -> Result<(), PredictError> {
        self.authority.clear();
        self.authority.resize(self.tracked.len(), BodyState::ZERO);
        self.authority_set.clear();
        self.authority_set.resize(self.tracked.len(), false);
        for (id, state) in bodies {
            let i = self
                .tracked
                .binary_search(id)
                .map_err(|_| PredictError::UnknownBody(*id))?;
            self.authority[i] = *state;
            self.authority_set[i] = true;
        }
        Ok(())
    }

    fn load_world(&mut self, snap: &World) {
        self.authority.clear();
        self.authority_set.clear();
        for id in &self.tracked {
            let alive = snap.is_alive(*id);
            self.authority.push(if alive {
                BodyState::read(snap, *id)
            } else {
                BodyState::ZERO
            });
            self.authority_set.push(alive);
        }
    }

    /// Compare the loaded authority with the history at `tick` and record per-body mismatch flags.
    fn compare(&mut self, tick: u64) -> ErrorSummary {
        let base = self.slot(tick) * self.tracked.len();
        self.body_over.clear();
        self.body_over.resize(self.tracked.len(), false);
        let (mut pos_sq, mut lin_sq, mut ang_sq, mut rot_sq) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
        let mut worst: Option<BodyId> = None;
        let mut over = 0u32;
        for (i, id) in self.tracked.iter().enumerate() {
            if !self.authority_set[i] {
                continue;
            }
            let a = &self.authority[i];
            let h = &self.states[base + i];
            let limits = self.limits_for(*id);
            let dp = (a.position - h.position).length_squared();
            let dl = (a.linear_velocity - h.linear_velocity).length_squared();
            let da = (a.angular_velocity - h.angular_velocity).length_squared();
            let dr = relative_rotation_sq(a.rotation, h.rotation);
            // A NaN anywhere counts as over threshold.
            let within = dp <= limits.position_sq
                && dl <= limits.linear_sq
                && da <= limits.angular_sq
                && dr <= limits.rotation_sq;
            if !within {
                self.body_over[i] = true;
                over += 1;
            }
            if worst.is_none() || dp > pos_sq {
                worst = Some(*id);
            }
            pos_sq = det_max(pos_sq, dp);
            lin_sq = det_max(lin_sq, dl);
            ang_sq = det_max(ang_sq, da);
            rot_sq = det_max(rot_sq, dr);
        }
        let sin_half = det_min(DetMath::sqrt(&PinnedLibm, rot_sq), 1.0);
        ErrorSummary {
            position: DetMath::sqrt(&PinnedLibm, pos_sq),
            rotation: 2.0 * DetMath::asin(&PinnedLibm, sin_half),
            linear_velocity: DetMath::sqrt(&PinnedLibm, lin_sq),
            angular_velocity: DetMath::sqrt(&PinnedLibm, ang_sq),
            worst_body: worst,
            bodies_over: over,
        }
    }

    fn capture_shown(&mut self, world: &World) {
        self.shown.clear();
        self.shown
            .extend(self.tracked.iter().map(|id| world.transform(*id)));
    }

    fn collect_corrections(&mut self, world: &World, use_tiers: bool) -> u32 {
        self.corrections.clear();
        for (i, id) in self.tracked.iter().enumerate() {
            if !world.is_alive(*id) {
                continue;
            }
            let after = world.transform(*id);
            if !transform_bits_eq(self.shown[i], after) {
                let tier = if use_tiers {
                    self.body_tiers.get(i).copied().unwrap_or(PredictionTier::Near)
                } else {
                    PredictionTier::Near
                };
                self.corrections.push(BodyCorrection {
                    id: *id,
                    shown_before: self.shown[i],
                    corrected_after: after,
                    tier,
                });
            }
        }
        self.corrections.len() as u32
    }

    /// Rewind to `from`, re-run to `tick`, write the authority, re-run to the present.
    fn resimulate(
        &mut self,
        world: &mut World,
        from: u64,
        tick: u64,
        authority: Authority<'_>,
        whole_world: bool,
    ) -> Result<(), PredictError> {
        let _span = tracing::trace_span!("phys_predict_resim", from, tick).entered();
        let present = self.present;
        let restored = {
            let c = &self.checkpoints[self.slot(from)];
            world.restore_snapshot(&c.bytes)?
        };
        if restored != from {
            self.reset();
            return Err(PredictError::TickMismatch {
                expected: from,
                found: restored,
            });
        }
        // From here on the world is behind the present. Every tick still runs so the world ends at
        // the present whatever fails; the first failure is kept and returned at the end.
        let mut failure: Option<PredictError> = None;
        let mut reproduced = true;
        let mut constraints = 0u64;
        for t in from..tick {
            self.replay_tick(world, t, &mut failure);
            constraints = constraints.saturating_add(world.last_solve_stats().constraints as u64);
            reproduced &= self.rerecord(world, t + 1);
        }
        if !reproduced {
            self.stats.history_mismatches += 1;
            debug_assert!(
                !self.settings.strict_check,
                "re-simulating ticks {from}..{tick} did not reproduce the recorded history"
            );
        }

        match authority {
            Authority::Bodies(bodies) => {
                for (id, state) in bodies {
                    apply_body_state(world, *id, state);
                }
            }
            Authority::Snapshot(bytes) => {
                debug_assert!(whole_world);
                // On error the world is unchanged (still at `tick`).
                if let Err(e) = world.restore_snapshot(bytes) {
                    failure.get_or_insert(e.into());
                }
            }
        }
        // The corrected tick becomes a checkpoint and everything predicted after it is replaced.
        for t in tick + 1..=present {
            let slot = self.slot(t);
            self.checkpoints[slot].valid = false;
        }
        self.record(world, tick);
        if let Err(e) = self.save_checkpoint(world, tick) {
            failure.get_or_insert(e);
        }
        for t in tick..present {
            self.replay_tick(world, t, &mut failure);
            constraints = constraints.saturating_add(world.last_solve_stats().constraints as u64);
            self.record(world, t + 1);
            if self.checkpoint_due(t + 1)
                && let Err(e) = self.save_checkpoint(world, t + 1)
            {
                failure.get_or_insert(e);
            }
        }
        self.stats.last_resim_constraints = constraints;
        match failure {
            Some(e) => {
                self.reset();
                Err(e)
            }
            None => Ok(()),
        }
    }

    /// Distance-tiered reconciliation (ADR-16727):
    /// - Near islands: selective subset rewind via `World::step_body_subset` (skipped completely
    ///   when no Near body exceeded threshold);
    /// - Mid islands: delta-carry snap onto present state for smooth visual blending;
    /// - Far islands: deterministic linear extrapolation from authoritative state at `tick`.
    fn reconcile_tiered(
        &mut self,
        world: &mut World,
        tick: u64,
        summary: ErrorSummary,
    ) -> Result<ReconcileReport, PredictError> {
        let _span = tracing::trace_span!("phys_predict_reconcile_tiered", tick).entered();
        let present = self.present;
        self.classify_tiers_inner(world, Some(tick));

        let mut near_over = 0u32;
        for (i, &over) in self.body_over.iter().enumerate() {
            if over && self.body_tiers[i] == PredictionTier::Near {
                near_over += 1;
            }
        }

        // Only Near discrepancies need a checkpoint rewind and budget check.
        let near_plan = if near_over > 0 {
            let Some(from) = (self.oldest..=tick).rev().find(|t| self.checkpoint(*t).is_some()) else {
                let oldest = self.checkpoint_ticks().next().unwrap_or(present);
                return Ok(self.too_old(tick, oldest));
            };
            let needed = present - from;
            if self.budget_used + needed > u64::from(self.settings.max_resim_ticks_per_frame) {
                return self.snap_present(world, tick, needed, summary);
            }
            Some((from, needed))
        } else {
            None
        };

        self.capture_shown(world);
        let mut failure: Option<PredictError> = None;
        let mut resim_constraints = 0u64;

        if let Some((from, needed)) = near_plan {
            // 1. Build active-body mask from Near tracked bodies and their present island-mates.
            self.active_mask.clear();
            self.active_mask.resize(world.body_count(), false);
            let mut island_scratch = core::mem::take(&mut self.island_scratch);
            for idx in 0..world.body_count() {
                let id = BodyId::from_index(idx as u32);
                if world.is_alive(id) && world.body_type(id) != BodyType::Dynamic {
                    self.active_mask[idx] = true;
                }
            }
            for (i, &id) in self.tracked.iter().enumerate() {
                if self.body_tiers[i] == PredictionTier::Near && world.is_alive(id) {
                    world.body_island_members(id, &mut island_scratch);
                    for &member in &island_scratch {
                        let m = member.index();
                        if m < self.active_mask.len() {
                            self.active_mask[m] = true;
                        }
                    }
                }
            }

            // 2. Save every live dynamic body's present state so non-Near bodies keep their
            //    present poses without stepping across `from..present`.
            self.saved_present.clear();
            for idx in 0..world.body_count() {
                let id = BodyId::from_index(idx as u32);
                if world.is_alive(id) && world.body_type(id) == BodyType::Dynamic {
                    self.saved_present
                        .push((id, BodyState::read(world, id), world.is_awake(id)));
                }
            }

            // 3. Restore checkpoint `from` and expand `active_mask` with island-mates at `from` so
            //    no island at `from` is split across active/inactive.
            let restored = {
                let c = &self.checkpoints[self.slot(from)];
                world.restore_snapshot(&c.bytes)?
            };
            if restored != from {
                self.island_scratch = island_scratch;
                self.reset();
                return Err(PredictError::TickMismatch {
                    expected: from,
                    found: restored,
                });
            }
            if world.body_count() > self.active_mask.len() {
                self.active_mask.resize(world.body_count(), false);
            }
            for idx in 0..world.body_count() {
                let id = BodyId::from_index(idx as u32);
                if world.is_alive(id) && world.body_type(id) != BodyType::Dynamic {
                    self.active_mask[idx] = true;
                }
            }
            for (i, &id) in self.tracked.iter().enumerate() {
                if self.body_tiers[i] == PredictionTier::Near && world.is_alive(id) {
                    world.body_island_members(id, &mut island_scratch);
                    for &member in &island_scratch {
                        let m = member.index();
                        if m < self.active_mask.len() {
                            self.active_mask[m] = true;
                        }
                    }
                }
            }
            self.island_scratch = island_scratch;

            // 4. Replay `from..tick` for active (Near) islands only.
            let mut reproduced = true;
            for t in from..tick {
                self.replay_tick_subset(world, t, &mut failure);
                resim_constraints =
                    resim_constraints.saturating_add(world.last_solve_stats().constraints as u64);
                reproduced &= self.rerecord_subset(world, t + 1);
            }
            if !reproduced {
                self.stats.history_mismatches += 1;
                debug_assert!(
                    !self.settings.strict_check,
                    "tiered Near replay ticks {from}..{tick} did not reproduce the recorded history"
                );
            }

            // 5. Write authoritative states for Near tracked bodies at `tick`.
            for (i, &id) in self.tracked.iter().enumerate() {
                if self.body_tiers[i] == PredictionTier::Near && self.authority_set[i] {
                    apply_body_state(world, id, &self.authority[i]);
                }
            }
            self.record_subset(world, tick);

            // Invalidate checkpoints after `from` (or `tick` when `from == tick`, where Mid/Far
            // are already at `tick` and the checkpoint can stay valid after Near updates).
            let invalidate_from = if from == tick {
                if let Err(e) = self.save_checkpoint(world, tick) {
                    failure.get_or_insert(e);
                }
                tick + 1
            } else {
                from + 1
            };
            for t in invalidate_from..=present {
                let slot = self.slot(t);
                self.checkpoints[slot].valid = false;
            }

            // 6. Replay `tick..present` for active (Near) islands only.
            for t in tick..present {
                self.replay_tick_subset(world, t, &mut failure);
                resim_constraints =
                    resim_constraints.saturating_add(world.last_solve_stats().constraints as u64);
                self.record_subset(world, t + 1);
            }

            // 7. Restore every non-Near dynamic body to its saved `present` state.
            for &(id, ref state, was_awake) in &self.saved_present {
                let is_active = self.active_mask.get(id.index()).copied().unwrap_or(false);
                if is_active || !world.is_alive(id) {
                    continue;
                }
                if was_awake {
                    apply_body_state(world, id, state);
                } else {
                    // A sleeping body keeps no speed, but the rewind gave it that of its past state.
                    world.set_linear_velocity(id, Vec3::ZERO);
                    world.set_angular_velocity(id, Vec3::ZERO);
                    world.set_body_transform(id, state.transform(), false);
                }
            }

            self.budget_used += needed;
            self.stats.near_resims += 1;
            self.stats.near_resim_ticks_total += needed;
        } else {
            self.stats.skipped_whole_world_rewinds += 1;
        }

        // 8. Apply Mid-tier snap-and-blend (delta carry onto present state, no rewind).
        let stride = self.tracked.len();
        let cap = self.cap as u64;
        let base = (tick % cap) as usize * stride;
        let mut mid_snapped = 0u32;
        for (i, &id) in self.tracked.iter().enumerate() {
            if self.body_tiers[i] != PredictionTier::Mid
                || !self.authority_set[i]
                || !self.body_over[i]
                || !world.is_alive(id)
            {
                continue;
            }
            let a = self.authority[i];
            let h = self.states[base + i];
            let now = BodyState::read(world, id);
            let dp = a.position - h.position;
            let dq = a.rotation.mul_quat(h.rotation.conjugate());
            let dlv = a.linear_velocity - h.linear_velocity;
            let dav = a.angular_velocity - h.angular_velocity;
            let snapped = BodyState {
                position: now.position + dp,
                rotation: dq.mul_quat(now.rotation).normalize(),
                linear_velocity: now.linear_velocity + dlv,
                angular_velocity: now.angular_velocity + dav,
            };
            apply_body_state(world, id, &snapped);
            // Propagate the Mid delta across history slots (tick..present) so subsequent
            // authority packets on intermediate ticks do not double-apply the same correction.
            self.states[base + i] = a;
            for t in (tick + 1)..present {
                let slot = (t % cap) as usize * stride + i;
                let s = &mut self.states[slot];
                s.position += dp;
                s.rotation = dq.mul_quat(s.rotation).normalize();
                s.linear_velocity += dlv;
                s.angular_velocity += dav;
            }
            mid_snapped += 1;
        }

        // 9. Apply Far-tier linear extrapolation from authoritative state at `tick`.
        let max_extrap = u64::from(self.settings.tiered.max_extrapolate_ticks);
        let elapsed_ticks = (present - tick).min(max_extrap);
        let dt_extrap = elapsed_ticks as f32 * self.settings.dt;
        let world_gravity = self
            .settings
            .tiered
            .extrapolate_with_gravity
            .then(|| world.def().gravity);
        let mut far_extrapolated = 0u32;
        for (i, &id) in self.tracked.iter().enumerate() {
            if self.body_tiers[i] != PredictionTier::Far
                || !self.authority_set[i]
                || !self.body_over[i]
                || !world.is_alive(id)
            {
                continue;
            }
            let g = if world.body_type(id) == BodyType::Dynamic {
                world_gravity
            } else {
                None
            };
            let auth = self.authority[i];
            let extrapolated = extrapolate_body_state(&auth, dt_extrap, g);
            apply_body_state(world, id, &extrapolated);
            // Record the extrapolated trajectory across history slots (tick..present) so
            // subsequent matching authority packets do not trigger redundant re-extrapolations.
            for t in tick..present {
                let step_ticks = (t - tick).min(max_extrap);
                let dt_t = step_ticks as f32 * self.settings.dt;
                let slot = (t % cap) as usize * stride + i;
                self.states[slot] = extrapolate_body_state(&auth, dt_t, g);
            }
            far_extrapolated += 1;
        }

        // 10. Record unified present state and refresh present checkpoint when needed.
        self.record(world, present);
        if (near_plan.is_some() || self.checkpoint(present).is_some())
            && let Err(e) = self.save_checkpoint(world, present)
        {
            failure.get_or_insert(e);
        }

        let bodies_corrected = self.collect_corrections(world, true);
        let near_corrected = self
            .corrections
            .iter()
            .filter(|c| c.tier == PredictionTier::Near)
            .count() as u32;
        self.stats.reconciles += 1;
        self.stats.tiered_reconciles += 1;
        self.stats.mid_snaps += u64::from(mid_snapped);
        self.stats.far_extrapolations += u64::from(far_extrapolated);
        self.stats.last_resim_constraints = resim_constraints;

        if let Some(e) = failure {
            self.reset();
            return Err(e);
        }

        Ok(ReconcileReport::Tiered {
            from_tick: near_plan.map(|(from, _)| from),
            near_ticks: near_plan.map_or(0, |(_, needed)| needed),
            max_error: summary,
            near_corrected,
            mid_snapped,
            far_extrapolated,
            bodies_corrected,
        })
    }

    fn record_subset(&mut self, world: &World, tick: u64) {
        let base = self.slot(tick) * self.tracked.len();
        for (i, &id) in self.tracked.iter().enumerate() {
            if self.active_mask.get(id.index()).copied().unwrap_or(false) {
                self.states[base + i] = BodyState::read(world, id);
            }
        }
    }

    fn rerecord_subset(&mut self, world: &World, tick: u64) -> bool {
        let base = self.slot(tick) * self.tracked.len();
        let mut same = true;
        for (i, &id) in self.tracked.iter().enumerate() {
            if self.active_mask.get(id.index()).copied().unwrap_or(false) {
                let now = BodyState::read(world, id);
                same &= now.bits_eq(&self.states[base + i]);
                self.states[base + i] = now;
            }
        }
        same
    }

    fn replay_tick_subset(&mut self, world: &mut World, t: u64, failure: &mut Option<PredictError>) {
        let slot = self.slot(t);
        for command in &self.commands[slot] {
            if let Some(target) = command_target_body(command)
                && !self.active_mask.get(target.index()).copied().unwrap_or(false)
            {
                continue;
            }
            if let Err(e) = command.apply(world) {
                failure.get_or_insert(e.into());
            }
            if world.body_count() > self.active_mask.len() {
                self.active_mask.resize(world.body_count(), true);
            }
        }
        world.step_body_subset(self.settings.dt, &self.active_mask);
        self.collect_replayed(world, t + 1);
    }

    /// Re-run tick `t`: apply its stored commands, step, collect the replayed events. A command that
    /// fails is skipped (its error kept in `failure` if it is the first) and the rest still apply,
    /// so the world always advances one tick.
    fn replay_tick(&mut self, world: &mut World, t: u64, failure: &mut Option<PredictError>) {
        for command in &self.commands[self.slot(t)] {
            if let Err(e) = command.apply(world) {
                failure.get_or_insert(e.into());
            }
        }
        world.step(self.settings.dt);
        self.collect_replayed(world, t + 1);
    }

    fn collect_replayed(&mut self, world: &World, tick: u64) {
        self.replayed.extend(
            world
                .continuous_hit_events()
                .iter()
                .map(|event| ReplayedEvent::ContinuousHit { tick, event: *event }),
        );
        self.replayed.extend(
            world
                .continuous_sensor_hits()
                .iter()
                .map(|hit| ReplayedEvent::SensorHit { tick, hit: *hit }),
        );
    }

    /// Over budget: carry the error found at `tick` onto the present state of each body that has an
    /// authority, then restart the history at the present.
    fn snap_present(
        &mut self,
        world: &mut World,
        tick: u64,
        needed: u64,
        summary: ErrorSummary,
    ) -> Result<ReconcileReport, PredictError> {
        self.capture_shown(world);
        let base = self.slot(tick) * self.tracked.len();
        for (i, id) in self.tracked.iter().enumerate() {
            if !self.authority_set[i] || !world.is_alive(*id) {
                continue;
            }
            let a = &self.authority[i];
            let h = &self.states[base + i];
            let now = BodyState::read(world, *id);
            let rotation = a.rotation.mul_quat(h.rotation.conjugate());
            let snapped = BodyState {
                position: now.position + (a.position - h.position),
                rotation: rotation.mul_quat(now.rotation).normalize(),
                linear_velocity: now.linear_velocity + (a.linear_velocity - h.linear_velocity),
                angular_velocity: now.angular_velocity + (a.angular_velocity - h.angular_velocity),
            };
            apply_body_state(world, *id, &snapped);
        }
        let corrected = self.collect_corrections(world, false);
        self.start(world)?;
        self.stats.reconciles += 1;
        self.stats.budget_exceeded += 1;
        Ok(ReconcileReport::BudgetExceeded {
            needed_ticks: needed,
            max_error: summary,
            bodies_corrected: corrected,
        })
    }
}

/// The body targeted by a per-body [`WorldCommand`], or `None` for world-level commands.
fn command_target_body(cmd: &WorldCommand) -> Option<BodyId> {
    match cmd {
        WorldCommand::WakeBody(id)
        | WorldCommand::SetLinearVelocity { id, .. }
        | WorldCommand::SetAngularVelocity { id, .. }
        | WorldCommand::SetTargetTransform { id, .. }
        | WorldCommand::SetMotionLocks { id, .. }
        | WorldCommand::SetUserData { id, .. } => Some(*id),
        WorldCommand::CreateBody(_)
        | WorldCommand::Step { .. }
        | WorldCommand::SetContactRecycleDistance { .. } => None,
    }
}

/// Squared length of the vector part of `a * conj(b)`: for unit quaternions, the squared sine of
/// half the relative rotation angle. It is the same for `q` and `-q` (the same rotation), and exactly
/// zero when `a` and `b` are equal, whatever their rounding from unit length.
fn relative_rotation_sq(a: Quaternion, b: Quaternion) -> f32 {
    let v = a.v.scale(b.s) - b.v.scale(a.s) - a.v.cross(b.v);
    v.length_squared()
}

/// Save `world` at `tick` as a framed snapshot into `out`, reusing its allocation; the bytes equal
/// [`World::save_snapshot`]'s at the same tick.
pub fn snapshot_into(world: &World, tick: u64, out: &mut Vec<u8>) -> Result<(), DetStateError> {
    state::snapshot_into(world, tick, out)
}
