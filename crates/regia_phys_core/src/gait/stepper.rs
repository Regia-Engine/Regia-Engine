// SPDX-License-Identifier: MPL-2.0
//! Deterministic legged gait stepper: body locomotion, per-leg foothold placement, obstacle
//! clearance, posture tracking, and footstep event emission (ADR-15581).
//!
//! # Exact operation order
//!
//! Each call to [`WalkerGaitStepper::step`] or [`WalkerGaitStepper::step_driven`]:
//!
//! 1. **FP environment guard.** Calls [`Mode::enter_step`] (in [`Mode::Strict`], resets FTZ/DAZ
//!    and rounding mode to IEEE default).
//! 2. **Validation.** Checks power-loss freeze, `dt <= 0.0` no-op, finite inputs, valid
//!    [`WalkerGaitParams`] and valid [`WalkerGaitState`] atomically on a local copy; errors leave
//!    `state` untouched.
//! 3. **Body step.**
//!    - Integrating mode: updates `yaw_rate`, `yaw`, horizontal velocity (with speed-interpolated
//!      turn rate `omega_spin..omega_turn`, optional performance scaling, turbo multiplier,
//!      separate braking, slope blocking/sliding, and optional jump/gravity/fall-drag under
//!      [`IntegrationRule::SemiImplicit`] or [`IntegrationRule::Leapfrog`]).
//!    - Driven mode: copies `position` XZ, `yaw`, `velocity`, and `airborne` from [`WalkerBody`];
//!      if horizontal travel exceeds `step_length` (teleport or origin shift) or the gait switched
//!      between modes, replants every foot at neutral and increments `replants`.
//! 4. **Pattern selection.** Above `idle_speed`, queries [`GaitPatternSet::select`] and blends
//!    phase offsets and duty factor over one stride cycle; at or below `idle_speed`, ends any
//!    in-flight blend by handing active swings to forced recovery steps.
//! 5. **Foot placement.**
//!    - Walking steady: advances the beat clock, lands finished swings (evaluating footholds on
//!      [`GaitGround`], recording [`FootStepEvent`] touchdowns/stomps), lifts next groups
//!      (recording [`FootStepEvent`] lift-offs), and updates stance and swinging foot targets.
//!    - Idle: finishes in-progress swings with rate-limited landing bends toward neutral, then
//!      steps any lift-off group exceeding `settle_distance` (or `turn_step_distance` /
//!      `turn_step_angle` during turn hold) to neutral without sliding.
//!    - Swinging feet follow a parabolic arc raised over sampled intermediate ground peaks when
//!      `obstacle_clearance > 0.0` and `obstacle_probe_samples > 0`.
//!    - Foothold validation checks vertical `ground_band`, surface normal slope `<= max_slope`,
//!      step rise/run `<= max_slope`, step vertical delta `<= max_step_height`, 3-D hip reach
//!      `<= max_reach[i]`, overhead headroom `>= min_headroom`, and optional [`FootholdHook`].
//!      Refused landings search up to `foothold_candidates` points on 8-point rings spaced by
//!      `foothold_spacing`, picking the closest ring with smallest vertical change; with none
//!      valid, the foot holds its lift-off foothold or hangs `hang_drop` below expected floor.
//! 6. **Forced reach recovery & posture.** Advances out-of-phase forced steps, updates body height
//!    toward the weighted foot floor plus `clearance`, forces steps for any planted foot beyond
//!    `max_reach[i]`, updates pitch/roll/attitude quaternion from the least-squares foot plane
//!    plus locomotion lean, refreshes `foot_phase`, `stability_margin`, `layer`, and commits.

use core::f32::consts::{FRAC_1_SQRT_2, PI, TAU};
use core::fmt;

use crate::arena::EntityId;
use crate::collide::response::{DiscAllow, DiscBody, DiscPushParams, DiscPushSolver};
use crate::det_math::{DetMath, Mode, PinnedLibm};
use crate::float::{canon_zero, det_clamp, det_max, det_min};
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Vec3, remainder};
use crate::query::floor::{FloorHitId, FloorKind};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

use super::ground::{FootholdCheckArgs, FootholdHook, GaitGround, GaitGroundHit, UP};
use super::pattern::{
    EVENT_EPS, GaitPattern, GaitPatternSet, MAX_LEGS, Schedule, TRIPOD_LEGS, leg_array, offset_delta,
    wrap_unit,
};
use super::posture::{GaitPosture, IDENTITY_QUAT, LeanInput, quat_from_xyzw};
use super::stability::{NO_SUPPORT_MARGIN, support_margin};
use super::stomp::{
    FootContactParams, FootContactResult, FootEventKind, FootStepEvent, resolve_foot_contacts,
};

/// Upper bound on [`WalkerGaitParams::foothold_candidates`] so per-step ground queries stay
/// bounded.
pub const MAX_FOOTHOLD_CANDIDATES: u32 = 64;

/// Upper bound on [`WalkerGaitParams::obstacle_probe_samples`] along a swinging foot's chord.
pub const MAX_OBSTACLE_PROBE_SAMPLES: u8 = 8;

/// Maximum foot transition events emitted in a single [`StepReport`].
pub const MAX_STEP_EVENTS: usize = MAX_LEGS * 2;

/// Local forward axis convention at `yaw == 0`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum ForwardAxis {
    /// Regia object convention: `+X` right, `+Y` up, `-Z` forward (`[-sin(yaw), 0, -cos(yaw)]`).
    #[default]
    NegZ,
    /// `+Z` forward convention: `+X` right, `+Y` up, `+Z` forward (`[sin(yaw), 0, cos(yaw)]`).
    PosZ,
}

impl StateHash for ForwardAxis {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match *self {
            Self::NegZ => 0,
            Self::PosZ => 1,
        });
    }
}

impl DetState for ForwardAxis {
    const STATE_TAG: [u8; 8] = *b"gfwdax\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match *self {
            Self::NegZ => 0,
            Self::PosZ => 1,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::NegZ),
            1 => Ok(Self::PosZ),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid ForwardAxis tag {v}"),
            }),
        }
    }
}

/// Time-integration scheme for the body step in integrating mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum IntegrationRule {
    /// Symplectic (semi-implicit) Euler: update velocity first, then advance position by `v * dt`.
    #[default]
    SemiImplicit,
    /// Velocity Verlet / leapfrog: half-kick velocity, advance position by `v_half * dt`, then
    /// complete the second half-kick.
    Leapfrog,
}

impl StateHash for IntegrationRule {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match *self {
            Self::SemiImplicit => 0,
            Self::Leapfrog => 1,
        });
    }
}

impl DetState for IntegrationRule {
    const STATE_TAG: [u8; 8] = *b"gintrl\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match *self {
            Self::SemiImplicit => 0,
            Self::Leapfrog => 1,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::SemiImplicit),
            1 => Ok(Self::Leapfrog),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid IntegrationRule tag {v}"),
            }),
        }
    }
}

/// Body locomotion settings used by [`WalkerGaitStepper::step`].
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WalkerMotionParams {
    /// Maximum forward speed, m/s (nonnegative).
    pub forward_speed: f32,
    /// Maximum reverse speed magnitude, m/s (nonnegative).
    pub reverse_speed: f32,
    /// Maximum lateral strafe speed magnitude, m/s (nonnegative).
    pub strafe_speed: f32,
    /// Speed multiplier applied while [`WalkerInput::turbo`] is true (`>= 1.0`).
    pub turbo_multiplier: f32,
    /// Ground acceleration rate, m/s² (positive).
    pub acceleration: f32,
    /// Ground braking deceleration when slowing down, m/s² (`0.0` reuses `acceleration`).
    pub braking: f32,
    /// Maximum yaw rate when stationary, rad/s (nonnegative).
    pub omega_spin: f32,
    /// Maximum yaw rate at full forward speed, rad/s (nonnegative).
    pub omega_turn: f32,
    /// Yaw angular acceleration while steering, rad/s² (positive; `f32::INFINITY` = instant).
    pub yaw_accel: f32,
    /// Yaw angular damping factor when steer input is zero, s⁻¹ (positive; `f32::INFINITY` =
    /// instant stop).
    pub yaw_damp: f32,
    /// Upward jump impulse velocity from grounded stance, m/s (`0.0` disables jumping).
    pub jump_velocity: f32,
    /// Downward gravity acceleration while airborne or sliding down steep ground, m/s²
    /// (nonnegative).
    pub gravity: f32,
    /// Fraction of ground acceleration available while airborne, in `[0, 1]`.
    pub air_control: f32,
    /// Quadratic vertical drag coefficient while falling (`drag = fall_drag * |v| * max(-vy, 0)`),
    /// per meter (nonnegative).
    pub fall_drag: f32,
    /// When true, body motion checks destination ground slope and step height against `max_slope`
    /// and `max_step_height`, blocking uphill climbs and sliding down steep slopes.
    pub block_steep_body: bool,
    /// When true, [`WalkerInput::performance`] scales speeds, acceleration, and turn rates.
    pub scale_by_performance: bool,
    /// Time-integration scheme for body velocity and position.
    pub integration: IntegrationRule,
}

impl WalkerMotionParams {
    /// Neutral Regia walker body defaults: 6 m/s forward, 4 m/s reverse, 3.5 m/s strafe,
    /// 14 m/s² acceleration, 1.8 rad/s spin, 1.2 rad/s turn, 9.81 m/s² gravity, steep blocking on.
    pub const REGIA: Self = Self {
        forward_speed: 6.0,
        reverse_speed: 4.0,
        strafe_speed: 3.5,
        turbo_multiplier: 1.0,
        acceleration: 14.0,
        braking: 0.0,
        omega_spin: 1.8,
        omega_turn: 1.2,
        yaw_accel: f32::INFINITY,
        yaw_damp: f32::INFINITY,
        jump_velocity: 0.0,
        gravity: 9.81,
        air_control: 0.2,
        fall_drag: 0.0,
        block_steep_body: true,
        scale_by_performance: true,
        integration: IntegrationRule::SemiImplicit,
    };

    /// Validate that every motion field is inside its documented range.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let nonneg = |v: f32| v.is_finite() && v >= 0.0;
        nonneg(self.forward_speed)
            && nonneg(self.reverse_speed)
            && nonneg(self.strafe_speed)
            && self.turbo_multiplier.is_finite()
            && self.turbo_multiplier >= 1.0
            && self.acceleration.is_finite()
            && self.acceleration > 0.0
            && nonneg(self.braking)
            && nonneg(self.omega_spin)
            && nonneg(self.omega_turn)
            && !self.yaw_accel.is_nan()
            && self.yaw_accel > 0.0
            && !self.yaw_damp.is_nan()
            && self.yaw_damp > 0.0
            && nonneg(self.jump_velocity)
            && nonneg(self.gravity)
            && (0.0..=1.0).contains(&self.air_control)
            && nonneg(self.fall_drag)
    }
}

impl Default for WalkerMotionParams {
    fn default() -> Self {
        Self::REGIA
    }
}

impl StateHash for WalkerMotionParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.forward_speed.hash_into(mix);
        self.reverse_speed.hash_into(mix);
        self.strafe_speed.hash_into(mix);
        self.turbo_multiplier.hash_into(mix);
        self.acceleration.hash_into(mix);
        self.braking.hash_into(mix);
        self.omega_spin.hash_into(mix);
        self.omega_turn.hash_into(mix);
        self.yaw_accel.hash_into(mix);
        self.yaw_damp.hash_into(mix);
        self.jump_velocity.hash_into(mix);
        self.gravity.hash_into(mix);
        self.air_control.hash_into(mix);
        self.fall_drag.hash_into(mix);
        self.block_steep_body.hash_into(mix);
        self.scale_by_performance.hash_into(mix);
        self.integration.hash_into(mix);
    }
}

impl DetState for WalkerMotionParams {
    const STATE_TAG: [u8; 8] = *b"gwmotp\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.forward_speed);
        w.f32(self.reverse_speed);
        w.f32(self.strafe_speed);
        w.f32(self.turbo_multiplier);
        w.f32(self.acceleration);
        w.f32(self.braking);
        w.f32(self.omega_spin);
        w.f32(self.omega_turn);
        w.f32(self.yaw_accel);
        w.f32(self.yaw_damp);
        w.f32(self.jump_velocity);
        w.f32(self.gravity);
        w.f32(self.air_control);
        w.f32(self.fall_drag);
        w.bool(self.block_steep_body);
        w.bool(self.scale_by_performance);
        self.integration.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let m = Self {
            forward_speed: r.f32()?,
            reverse_speed: r.f32()?,
            strafe_speed: r.f32()?,
            turbo_multiplier: r.f32()?,
            acceleration: r.f32()?,
            braking: r.f32()?,
            omega_spin: r.f32()?,
            omega_turn: r.f32()?,
            yaw_accel: r.f32()?,
            yaw_damp: r.f32()?,
            jump_velocity: r.f32()?,
            gravity: r.f32()?,
            air_control: r.f32()?,
            fall_drag: r.f32()?,
            block_steep_body: r.bool()?,
            scale_by_performance: r.bool()?,
            integration: IntegrationRule::load(r)?,
        };
        if !m.is_valid() {
            return Err(DetStateError::BadValue {
                detail: "invalid WalkerMotionParams".into(),
            });
        }
        Ok(m)
    }
}

/// Complete configuration for a deterministic legged walker gait.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WalkerGaitParams {
    /// Body locomotion parameters (used by integrating mode).
    pub motion: WalkerMotionParams,
    /// Local forward axis convention at `yaw == 0`.
    pub forward_axis: ForwardAxis,
    /// Ground travel distance during one foot stance, meters (positive).
    pub step_length: f32,
    /// Body center height above the weighted foot floor, meters (nonnegative).
    pub clearance: f32,
    /// Base parabolic swing apex height above the lift-off-to-landing chord, meters (nonnegative).
    pub swing_lift: f32,
    /// Maximum allowed surface and footstep rise/run slope (nonnegative).
    pub max_slope: f32,
    /// Maximum vertical elevation change allowed for a single footstep, meters (positive;
    /// `f32::INFINITY` disables the separate step-height cap).
    pub max_step_height: f32,
    /// Minimum vertical clearance above intermediate ground peaks sampled along a swinging foot's
    /// chord, meters (`0.0` disables intermediate obstacle lift).
    pub obstacle_clearance: f32,
    /// Number of evenly spaced intermediate probes along a swinging foot's XZ chord
    /// (`0..=MAX_OBSTACLE_PROBE_SAMPLES`).
    pub obstacle_probe_samples: u8,
    /// Minimum vertical headroom required below [`GaitGround::ceiling_over`], meters (`0.0`
    /// disables ceiling headroom checks).
    pub min_headroom: f32,
    /// Ground speed at or below which the walker enters idle settling and turn-in-place stepping,
    /// m/s (nonnegative).
    pub idle_speed: f32,
    /// Local `[right, forward]` hip attachment offsets in meters for legs `0..legs`.
    pub hip_offsets: [[f32; 2]; MAX_LEGS],
    /// Distance threshold from neutral at idle beyond which a foot steps to neutral, meters
    /// (nonnegative).
    pub settle_distance: f32,
    /// Duration of one idle beat or forced reach-recovery swing, seconds (positive).
    pub settle_period: f32,
    /// Distance threshold from rotated neutral while turning in place, meters (nonnegative).
    pub turn_step_distance: f32,
    /// Angle threshold between foot vector and rotated neutral while turning in place, radians in
    /// `[0, pi]`.
    pub turn_step_angle: f32,
    /// Half-height of the vertical floor search band around `expected_floor`, meters (positive;
    /// `f32::INFINITY` accepts any finite elevation).
    pub ground_band: f32,
    /// Number of ring search candidates around a refused nominal foothold
    /// (`0..=MAX_FOOTHOLD_CANDIDATES`; 8 per ring).
    pub foothold_candidates: u32,
    /// Radial distance between foothold search rings, meters (positive, finite).
    pub foothold_spacing: f32,
    /// Per-leg maximum 3-D distance from hip to planted foot before a forced step triggers, meters
    /// (positive; `f32::INFINITY` disables reach enforcement).
    pub max_reach: [f32; MAX_LEGS],
    /// Distance below `expected_floor` at which an ungrounded foot hangs, meters (nonnegative).
    pub hang_drop: f32,
    /// Speed-selected gait pattern set (`leg_count()` determines active legs).
    pub patterns: GaitPatternSet,
    /// Body height smoothing, foot-plane tilt, and locomotion lean parameters.
    pub posture: GaitPosture,
    /// Foot pad contact radii, disc mode, and stomp thresholds for [`DiscPushSolver`].
    pub contacts: FootContactParams,
    /// Optional deterministic escape-hatch foothold filter (not serialized in snapshots).
    pub foothold_hook: Option<FootholdHook>,
}

impl WalkerGaitParams {
    /// Neutral Regia six-leg tripod defaults: symmetric 3×2 stance (`±1.35 m` right,
    /// `+1.6 / 0.0 / -1.6 m` forward), `1.6 m` step length, `1.4 m` body clearance, `0.45 m`
    /// swing lift, `0.85` max slope, `1.0 m` max step height, `0.25 m` obstacle clearance with
    /// 3 chord probes, `4.5 m` leg reach, smooth foot-plane posture, and `0.45 m` stomp foot pads.
    #[must_use]
    pub fn regia_hexapod() -> Self {
        let hips = leg_array(
            [
                [-1.35, 2.2],
                [1.35, 2.2],
                [-1.85, 0.0],
                [1.85, 0.0],
                [-1.35, -2.2],
                [1.35, -2.2],
            ],
            [0.0, 0.0],
        );
        Self {
            motion: WalkerMotionParams::REGIA,
            forward_axis: ForwardAxis::NegZ,
            step_length: 1.2,
            clearance: 1.4,
            swing_lift: 0.45,
            max_slope: 0.85,
            max_step_height: 1.0,
            obstacle_clearance: 0.25,
            obstacle_probe_samples: 3,
            min_headroom: 0.0,
            idle_speed: 0.15,
            hip_offsets: hips,
            settle_distance: 0.15,
            settle_period: 0.28,
            turn_step_distance: 0.25,
            turn_step_angle: 0.35,
            ground_band: 2.5,
            foothold_candidates: 24,
            foothold_spacing: 0.35,
            max_reach: [4.5; MAX_LEGS],
            hang_drop: 0.6,
            patterns: GaitPatternSet::tripod(),
            posture: GaitPosture::REGIA,
            contacts: FootContactParams::REGIA,
            foothold_hook: None,
        }
    }

    /// Validate all settings; returns [`GaitError::Pattern`] for pattern errors and
    /// [`GaitError::Settings`] for any invalid scalar or array parameter.
    pub fn validate(&self) -> Result<(), GaitError> {
        self.patterns.validate()?;
        let legs = self.legs();
        let nonneg = [
            self.clearance,
            self.swing_lift,
            self.max_slope,
            self.obstacle_clearance,
            self.min_headroom,
            self.idle_speed,
            self.settle_distance,
            self.turn_step_distance,
            self.hang_drop,
        ];
        if !self.motion.is_valid()
            || nonneg.iter().any(|x| !x.is_finite() || *x < 0.0)
            || !self.step_length.is_finite()
            || self.step_length <= 0.0
            || self.max_step_height.is_nan()
            || self.max_step_height <= 0.0
            || self.obstacle_probe_samples > MAX_OBSTACLE_PROBE_SAMPLES
            || self.hip_offsets[..legs].iter().flatten().any(|x| !x.is_finite())
            || !self.settle_period.is_finite()
            || self.settle_period <= 0.0
            || !(0.0..=PI).contains(&self.turn_step_angle)
            || self.ground_band.is_nan()
            || self.ground_band <= 0.0
            || self.foothold_candidates > MAX_FOOTHOLD_CANDIDATES
            || !self.foothold_spacing.is_finite()
            || self.foothold_spacing <= 0.0
            || self.max_reach[..legs].iter().any(|r| r.is_nan() || *r <= 0.0)
            || !self.posture.is_valid()
            || !self.contacts.is_valid(legs)
        {
            return Err(GaitError::Settings);
        }
        Ok(())
    }

    /// Active leg count from [`Self::patterns`].
    #[must_use]
    pub fn legs(&self) -> usize {
        self.patterns.leg_count().min(MAX_LEGS)
    }

    /// Duration of one stance beat at horizontal `speed`, seconds (`f32::INFINITY` at or below
    /// `idle_speed`).
    #[must_use]
    pub fn step_period_at_speed(&self, speed: f32) -> f32 {
        if speed <= self.idle_speed {
            f32::INFINITY
        } else {
            self.step_length / speed
        }
    }
}

impl Default for WalkerGaitParams {
    fn default() -> Self {
        Self::regia_hexapod()
    }
}

impl StateHash for WalkerGaitParams {
    fn hash_into(&self, mix: &mut Mix) {
        let legs = self.legs();
        self.motion.hash_into(mix);
        self.forward_axis.hash_into(mix);
        self.step_length.hash_into(mix);
        self.clearance.hash_into(mix);
        self.swing_lift.hash_into(mix);
        self.max_slope.hash_into(mix);
        self.max_step_height.hash_into(mix);
        self.obstacle_clearance.hash_into(mix);
        mix.u64(u64::from(self.obstacle_probe_samples));
        self.min_headroom.hash_into(mix);
        self.idle_speed.hash_into(mix);
        for h in &self.hip_offsets[..legs] {
            h[0].hash_into(mix);
            h[1].hash_into(mix);
        }
        self.settle_distance.hash_into(mix);
        self.settle_period.hash_into(mix);
        self.turn_step_distance.hash_into(mix);
        self.turn_step_angle.hash_into(mix);
        self.ground_band.hash_into(mix);
        mix.u64(u64::from(self.foothold_candidates));
        self.foothold_spacing.hash_into(mix);
        for &r in &self.max_reach[..legs] {
            r.hash_into(mix);
        }
        self.hang_drop.hash_into(mix);
        self.patterns.hash_into(mix);
        self.posture.hash_into(mix);
        self.contacts.hash_into(mix);
        mix.u64(u64::from(self.foothold_hook.is_some()));
    }
}

impl DetState for WalkerGaitParams {
    const STATE_TAG: [u8; 8] = *b"gwgaitp\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        self.motion.save(w);
        self.forward_axis.save(w);
        w.f32(self.step_length);
        w.f32(self.clearance);
        w.f32(self.swing_lift);
        w.f32(self.max_slope);
        w.f32(self.max_step_height);
        w.f32(self.obstacle_clearance);
        w.u8(self.obstacle_probe_samples);
        w.f32(self.min_headroom);
        w.f32(self.idle_speed);
        for h in &self.hip_offsets {
            w.f32(h[0]);
            w.f32(h[1]);
        }
        w.f32(self.settle_distance);
        w.f32(self.settle_period);
        w.f32(self.turn_step_distance);
        w.f32(self.turn_step_angle);
        w.f32(self.ground_band);
        w.u32(self.foothold_candidates);
        w.f32(self.foothold_spacing);
        for &r in &self.max_reach {
            w.f32(r);
        }
        w.f32(self.hang_drop);
        self.patterns.save(w);
        self.posture.save(w);
        self.contacts.save(w);
        w.bool(self.foothold_hook.is_some());
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let motion = WalkerMotionParams::load(r)?;
        let forward_axis = ForwardAxis::load(r)?;
        let step_length = r.f32()?;
        let clearance = r.f32()?;
        let swing_lift = r.f32()?;
        let max_slope = r.f32()?;
        let max_step_height = r.f32()?;
        let obstacle_clearance = r.f32()?;
        let obstacle_probe_samples = r.u8()?;
        let min_headroom = r.f32()?;
        let idle_speed = r.f32()?;
        let mut hip_offsets = [[0.0; 2]; MAX_LEGS];
        for h in &mut hip_offsets {
            h[0] = r.f32()?;
            h[1] = r.f32()?;
        }
        let settle_distance = r.f32()?;
        let settle_period = r.f32()?;
        let turn_step_distance = r.f32()?;
        let turn_step_angle = r.f32()?;
        let ground_band = r.f32()?;
        let foothold_candidates = r.u32()?;
        let foothold_spacing = r.f32()?;
        let mut max_reach = [0.0; MAX_LEGS];
        for slot in &mut max_reach {
            *slot = r.f32()?;
        }
        let hang_drop = r.f32()?;
        let patterns = GaitPatternSet::load(r)?;
        let posture = GaitPosture::load(r)?;
        let contacts = FootContactParams::load_for_legs(r, patterns.leg_count())?;
        let had_hook = r.bool()?;
        if had_hook {
            return Err(DetStateError::BadValue {
                detail: "WalkerGaitParams snapshot recorded a FootholdHook; reattach hooks after load".into(),
            });
        }
        let params = Self {
            motion,
            forward_axis,
            step_length,
            clearance,
            swing_lift,
            max_slope,
            max_step_height,
            obstacle_clearance,
            obstacle_probe_samples,
            min_headroom,
            idle_speed,
            hip_offsets,
            settle_distance,
            settle_period,
            turn_step_distance,
            turn_step_angle,
            ground_band,
            foothold_candidates,
            foothold_spacing,
            max_reach,
            hang_drop,
            patterns,
            posture,
            contacts,
            foothold_hook: None,
        };
        params.validate().map_err(|_| DetStateError::BadValue {
            detail: "invalid WalkerGaitParams".into(),
        })?;
        Ok(params)
    }
}

/// Control inputs for one tick of [`WalkerGaitStepper::step`].
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WalkerInput {
    /// Forward/reverse throttle in `[-1, 1]`.
    pub forward: f32,
    /// Lateral strafe command in `[-1, 1]`.
    pub strafe: f32,
    /// Steering yaw command in `[-1, 1]`.
    pub steer: f32,
    /// Vertical aim lean input in `[-1, 1]`.
    pub aim: f32,
    /// Jump command edge/level.
    pub jump: bool,
    /// Turbo boost modifier.
    pub turbo: bool,
    /// Crouch / hold-stance modifier (zeroes target translation).
    pub crouch: bool,
    /// Mobility performance scale in `[0, 1]` (e.g., leg damage factor; default `1.0`).
    pub performance: f32,
}

impl Default for WalkerInput {
    fn default() -> Self {
        Self {
            forward: 0.0,
            strafe: 0.0,
            steer: 0.0,
            aim: 0.0,
            jump: false,
            turbo: false,
            crouch: false,
            performance: 1.0,
        }
    }
}

impl WalkerInput {
    fn is_finite(&self) -> bool {
        self.forward.is_finite()
            && self.strafe.is_finite()
            && self.steer.is_finite()
            && self.aim.is_finite()
            && self.performance.is_finite()
    }
}

/// Externally integrated body pose supplied to [`WalkerGaitStepper::step_driven`].
#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WalkerBody {
    /// Body center in world meters (XZ copied; Y used on construction/replant or while airborne).
    pub position: [f32; 3],
    /// Heading in radians about `+Y`.
    pub yaw: f32,
    /// World velocity in m/s (XZ length advances gait phase).
    pub velocity: [f32; 3],
    /// Forward/reverse throttle for locomotion pitch lean (`[-1, 1]`).
    pub throttle: f32,
    /// Lateral strafe for locomotion roll lean (`[-1, 1]`).
    pub strafe: f32,
    /// Vertical aim input for pitch lean (`[-1, 1]`).
    pub aim: f32,
    /// True when the external body is airborne (feet hang until grounded).
    pub airborne: bool,
}

impl WalkerBody {
    fn is_finite(&self) -> bool {
        self.position
            .iter()
            .chain(&self.velocity)
            .chain([&self.yaw, &self.throttle, &self.strafe, &self.aim])
            .all(|v| v.is_finite())
    }
}

/// World-space foot target, contact status, and ground metadata for one leg.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FootTarget {
    /// World `[x, y, z]` position in meters.
    pub position: [f32; 3],
    /// True while the foot is load-bearing on the ground.
    pub planted: bool,
    /// Unit outward ground normal at the foot (or `+Y` while hanging).
    pub normal: [f32; 3],
    /// Surface category of the supporting ground hit.
    pub kind: FloorKind,
    /// Multi-level floor layer index (`0` open ground; `1..` under cover).
    pub layer: u32,
    /// Surface element id of the supporting ground hit.
    pub hit_id: FloorHitId,
}

impl Default for FootTarget {
    fn default() -> Self {
        Self {
            position: [0.0; 3],
            planted: false,
            normal: UP,
            kind: FloorKind::Terrain,
            layer: 0,
            hit_id: FloorHitId::Terrain,
        }
    }
}

impl StateHash for FootTarget {
    fn hash_into(&self, mix: &mut Mix) {
        self.position.hash_into(mix);
        self.planted.hash_into(mix);
        self.normal.hash_into(mix);
        self.kind.hash_into(mix);
        mix.u64(u64::from(self.layer));
        self.hit_id.hash_into(mix);
    }
}

impl DetState for FootTarget {
    const STATE_TAG: [u8; 8] = *b"gfoottgt";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.f32(self.position[0]);
        w.f32(self.position[1]);
        w.f32(self.position[2]);
        w.bool(self.planted);
        w.f32(self.normal[0]);
        w.f32(self.normal[1]);
        w.f32(self.normal[2]);
        self.kind.save(w);
        w.u32(self.layer);
        self.hit_id.save(w);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            position: [r.f32()?, r.f32()?, r.f32()?],
            planted: r.bool()?,
            normal: [r.f32()?, r.f32()?, r.f32()?],
            kind: FloorKind::load(r)?,
            layer: r.u32()?,
            hit_id: FloorHitId::load(r)?,
        })
    }
}

/// Per-foot state machine mode alongside its scheduled pattern turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FootMode {
    /// Follows the active gait pattern schedule.
    #[default]
    Pattern,
    /// Executing an out-of-phase reach-recovery or post-blend swing over `settle_period`.
    Forced,
    /// Landed a forced step while its pattern turn is still swinging; stays planted until its turn
    /// ends.
    Waiting,
    /// No valid foothold found; hangs `hang_drop` below expected floor until a later swing lands.
    Hanging,
}

impl StateHash for FootMode {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match *self {
            Self::Pattern => 0,
            Self::Forced => 1,
            Self::Waiting => 2,
            Self::Hanging => 3,
        });
    }
}

impl DetState for FootMode {
    const STATE_TAG: [u8; 8] = *b"gftmode\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match *self {
            Self::Pattern => 0,
            Self::Forced => 1,
            Self::Waiting => 2,
            Self::Hanging => 3,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Pattern),
            1 => Ok(Self::Forced),
            2 => Ok(Self::Waiting),
            3 => Ok(Self::Hanging),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid FootMode tag {v}"),
            }),
        }
    }
}

/// Which stepper entry point last advanced a [`WalkerGaitState`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum GaitMode {
    /// Body integrated inside [`WalkerGaitStepper::step`].
    #[default]
    Integrating,
    /// Body supplied by the host via [`WalkerGaitStepper::step_driven`].
    Driven,
}

impl StateHash for GaitMode {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(match *self {
            Self::Integrating => 0,
            Self::Driven => 1,
        });
    }
}

impl DetState for GaitMode {
    const STATE_TAG: [u8; 8] = *b"ggmode\0\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u8(match *self {
            Self::Integrating => 0,
            Self::Driven => 1,
        });
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            0 => Ok(Self::Integrating),
            1 => Ok(Self::Driven),
            v => Err(DetStateError::BadValue {
                detail: format!("invalid GaitMode tag {v}"),
            }),
        }
    }
}

/// Refusal error from gait construction or stepping. State is never mutated on error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GaitError {
    /// Invalid geometry, posture, motion, or contact parameters.
    Settings,
    /// Nonfinite input, body, origin shift, or timestep.
    Input,
    /// Corrupted or overflowing gait state.
    State,
    /// Nonfinite ground query coordinates, height, or normal (or zero-length normal).
    Floor,
    /// Single step advances more than one stance period; subdivide `dt`.
    StepTooLarge,
    /// Invalid pattern, pattern set, or leg-count mismatch between params and state.
    Pattern,
}

impl GaitError {
    /// Stable lowercase ASCII error code for agent protocol and logging.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Settings => "gait_settings",
            Self::Input => "gait_input",
            Self::State => "gait_state",
            Self::Floor => "gait_floor",
            Self::StepTooLarge => "gait_step_too_large",
            Self::Pattern => "gait_pattern",
        }
    }
}

impl fmt::Display for GaitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for GaitError {}

/// Complete lockstep state of a legged walker gait.
///
/// Implements [`DetState`] (`Snapshot`) and [`StateHash`]; saving, restoring, and stepping gives
/// bit-identical results on every supported target.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WalkerGaitState {
    /// Body center position in world meters.
    pub position: [f32; 3],
    /// Heading in radians about `+Y`.
    pub yaw: f32,
    /// Current yaw angular velocity, rad/s.
    pub yaw_rate: f32,
    /// Body world velocity, m/s.
    pub velocity: [f32; 3],
    /// Progress through the active beat in `[0, 1)`.
    pub phase: f32,
    /// True while the current beat belongs to leg 0's lift-off group.
    pub swing_a: bool,
    /// Freeze state and skip floor queries while true.
    pub power_lost: bool,
    /// True while the walker body is airborne (jump or fall).
    pub airborne: bool,
    /// Current floor layer index inferred from planted feet (`0` open ground, `1..` under cover).
    pub layer: u32,
    /// Per-leg world foot targets; active entries are `feet[..leg_count()]`.
    pub feet: [FootTarget; MAX_LEGS],
    /// Entry point that last stepped this state.
    pub mode: GaitMode,
    /// Number of neutral replants caused by teleports or mode switches (saturating).
    pub replants: u32,
    /// True when idle with no active swing and every foot within settle tolerance.
    pub settled: bool,
    /// Count of refused footholds (saturating).
    pub refused: u32,
    /// Count of forced out-of-phase reach steps (saturating).
    pub forced_steps: u32,
    /// Per-foot auxiliary mode (`Pattern`, `Forced`, `Waiting`, `Hanging`).
    pub foot_modes: [FootMode; MAX_LEGS],
    /// Active leg count (`1..=MAX_LEGS`).
    pub legs: u8,
    /// Active beat index in the current pattern's schedule.
    pub beat: u8,
    /// Active gait pattern (mid-switch: blended pattern).
    pub pattern: GaitPattern,
    /// Target pattern index inside [`WalkerGaitParams::patterns`].
    pub pattern_index: u8,
    /// True while blending between two patterns.
    pub blending: bool,
    /// Pattern blend progress in `[0, 1)`.
    pub blend: f32,
    /// Per-foot cycle phase in `[0, 1)`.
    pub foot_phase: [f32; MAX_LEGS],
    /// Static stability margin in meters (`NO_SUPPORT_MARGIN` when no foot is planted).
    pub stability_margin: f32,
    /// Target body height before height ease/slew, meters.
    pub body_height_target: f32,
    /// Body pitch in radians (positive raises nose).
    pub pitch: f32,
    /// Body roll in radians (positive raises local `+X` side).
    pub roll: f32,
    /// Pitch angular velocity, rad/s.
    pub pitch_rate: f32,
    /// Roll angular velocity, rad/s.
    pub roll_rate: f32,
    /// Body local tilt quaternion `[x, y, z, w]`.
    pub attitude: [f32; 4],
    pub(crate) lift_off: [[f32; 3]; MAX_LEGS],
    pub(crate) swing_heading: [f32; 2],
    pub(crate) forced_phase: [f32; MAX_LEGS],
    pub(crate) swinging: [bool; MAX_LEGS],
    pub(crate) swing_progress: [f32; MAX_LEGS],
    pub(crate) swing_start: [f32; MAX_LEGS],
    pub(crate) leg_heading: [[f32; 2]; MAX_LEGS],
    pub(crate) blend_from: GaitPattern,
    pub(crate) cycle: f32,
    pub(crate) swing_floor: [f32; MAX_LEGS],
    pub(crate) swing_grounded: [bool; MAX_LEGS],
    pub(crate) swing_lift_eff: [f32; MAX_LEGS],
    pub(crate) turn_hold: f32,
}

impl WalkerGaitState {
    /// Active feet slice (`&self.feet[..self.leg_count()]`).
    #[must_use]
    pub fn feet(&self) -> &[FootTarget] {
        &self.feet[..self.leg_count()]
    }

    /// Number of active legs as `usize`.
    #[must_use]
    pub fn leg_count(&self) -> usize {
        usize::from(self.legs).min(MAX_LEGS)
    }

    /// True while leg `leg` is in its scheduled pattern swing.
    #[must_use]
    pub fn is_swinging(&self, leg: usize) -> bool {
        self.swinging.get(leg).copied().unwrap_or(false)
    }

    /// Bitmask of planted legs (bit `i` is set iff `feet[i].planted`).
    #[must_use]
    pub fn planted_mask(&self) -> u16 {
        let mut mask = 0_u16;
        for (i, foot) in self.feet().iter().enumerate() {
            if foot.planted {
                mask |= 1_u16 << i;
            }
        }
        mask
    }

    /// Local body tilt quaternion as a solver [`Quaternion`].
    #[must_use]
    pub fn attitude_quat(&self) -> Quaternion {
        quat_from_xyzw(self.attitude)
    }

    /// World body orientation quaternion: `q_yaw(yaw) * attitude_quat()`.
    #[must_use]
    pub fn world_rotation<M: DetMath + ?Sized>(&self, math: &M) -> Quaternion {
        let (sy, cy) = DetMath::sin_cos(math, self.yaw * 0.5);
        let qy = Quaternion::new(Vec3::new(0.0, sy, 0.0), cy);
        qy.mul_quat(self.attitude_quat())
    }

    /// Subtract a world-origin shift from body, feet, and swing history atomically.
    pub fn shift_origin(&mut self, shift: [f32; 3]) -> Result<(), GaitError> {
        if shift.iter().any(|x| !x.is_finite()) {
            return Err(GaitError::Input);
        }
        let mut next = *self;
        let legs = next.leg_count();
        for point in core::iter::once(&mut next.position)
            .chain(next.feet[..legs].iter_mut().map(|f| &mut f.position))
            .chain(next.lift_off[..legs].iter_mut())
        {
            for (v, off) in point.iter_mut().zip(shift) {
                *v -= off;
            }
        }
        next.body_height_target -= shift[1];
        for fl in &mut next.swing_floor[..legs] {
            *fl -= shift[1];
        }
        next.validate()?;
        *self = next;
        Ok(())
    }

    fn blank(params: &WalkerGaitParams, position: [f32; 3], yaw: f32, mode: GaitMode, speed: f32) -> Self {
        let index = params.patterns.select_start(speed);
        let pattern = params.patterns.patterns[index];
        let legs = params.legs();
        let mut swing_lift_eff = [0.0; MAX_LEGS];
        for slot in &mut swing_lift_eff[..legs] {
            *slot = params.swing_lift;
        }
        Self {
            position,
            yaw,
            yaw_rate: 0.0,
            velocity: [0.0; 3],
            phase: 0.0,
            swing_a: true,
            power_lost: false,
            airborne: false,
            layer: 0,
            feet: [FootTarget::default(); MAX_LEGS],
            mode,
            replants: 0,
            settled: true,
            refused: 0,
            forced_steps: 0,
            foot_modes: [FootMode::Pattern; MAX_LEGS],
            legs: params.legs() as u8,
            beat: 0,
            pattern,
            pattern_index: index as u8,
            blending: false,
            blend: 0.0,
            foot_phase: [0.0; MAX_LEGS],
            stability_margin: 0.0,
            body_height_target: position[1],
            pitch: 0.0,
            roll: 0.0,
            pitch_rate: 0.0,
            roll_rate: 0.0,
            attitude: IDENTITY_QUAT,
            lift_off: [[0.0; 3]; MAX_LEGS],
            swing_heading: [0.0; 2],
            forced_phase: [0.0; MAX_LEGS],
            swinging: [false; MAX_LEGS],
            swing_progress: [0.0; MAX_LEGS],
            swing_start: [0.0; MAX_LEGS],
            leg_heading: [[0.0; 2]; MAX_LEGS],
            blend_from: pattern,
            cycle: 0.0,
            swing_floor: [0.0; MAX_LEGS],
            swing_grounded: [false; MAX_LEGS],
            swing_lift_eff,
            turn_hold: 0.0,
        }
    }

    fn adopt(&mut self, body: WalkerBody) {
        self.position[0] = body.position[0];
        self.position[2] = body.position[2];
        if body.airborne {
            self.position[1] = body.position[1];
        }
        self.yaw = body.yaw;
        self.velocity = body.velocity;
        self.airborne = body.airborne;
    }

    fn validate(&self) -> Result<(), GaitError> {
        let legs = usize::from(self.legs);
        let finite = self
            .position
            .iter()
            .chain(&self.velocity)
            .chain(
                self.feet[..legs.min(MAX_LEGS)]
                    .iter()
                    .flat_map(|f| f.position.iter().chain(&f.normal)),
            )
            .chain(self.lift_off[..legs.min(MAX_LEGS)].iter().flatten())
            .chain(&self.swing_heading)
            .chain(self.leg_heading[..legs.min(MAX_LEGS)].iter().flatten())
            .chain(&self.swing_floor[..legs.min(MAX_LEGS)])
            .chain(&self.swing_lift_eff[..legs.min(MAX_LEGS)])
            .chain(&self.attitude)
            .chain([
                &self.yaw,
                &self.yaw_rate,
                &self.body_height_target,
                &self.pitch,
                &self.roll,
                &self.pitch_rate,
                &self.roll_rate,
                &self.turn_hold,
            ])
            .all(|v| v.is_finite());
        if !finite
            || !(0.0..1.0).contains(&self.phase)
            || !(0.0..1.0).contains(&self.blend)
            || !(0.0..1.0).contains(&self.cycle)
            || self.forced_phase[..legs.min(MAX_LEGS)]
                .iter()
                .any(|p| !(0.0..1.0).contains(p))
            || self.swing_progress[..legs.min(MAX_LEGS)]
                .iter()
                .any(|p| !(0.0..=1.0).contains(p))
            || self.swing_start[..legs.min(MAX_LEGS)]
                .iter()
                .any(|p| !(0.0..1.0).contains(p))
            || self.foot_phase[..legs.min(MAX_LEGS)]
                .iter()
                .any(|p| !(0.0..1.0).contains(p))
            || legs == 0
            || legs > MAX_LEGS
        {
            return Err(GaitError::State);
        }
        if self.pattern.legs != self.legs || self.blend_from.legs != self.legs {
            return Err(GaitError::Pattern);
        }
        self.pattern.validate()?;
        self.blend_from.validate()
    }

    fn expected_floor(&self, params: &WalkerGaitParams) -> f32 {
        self.body_height_target - params.clearance
    }

    fn hang_point(&self, params: &WalkerGaitParams, i: usize, frame: Frame) -> [f32; 3] {
        let [x, z] = hip(self.position, frame, params.hip_offsets[i]);
        [x, self.expected_floor(params) - params.hang_drop, z]
    }

    fn hang(&mut self, params: &WalkerGaitParams, i: usize, frame: Frame) -> FootTarget {
        self.foot_modes[i] = FootMode::Hanging;
        self.refused = self.refused.saturating_add(1);
        FootTarget {
            position: self.hang_point(params, i, frame),
            planted: false,
            normal: UP,
            kind: FloorKind::Terrain,
            layer: self.layer,
            hit_id: FloorHitId::Terrain,
        }
    }

    fn reach<M: DetMath + ?Sized>(&self, math: &M, params: &WalkerGaitParams, i: usize, frame: Frame) -> f32 {
        let [hx, hz] = hip(self.position, frame, params.hip_offsets[i]);
        let foot = self.feet[i].position;
        let dx = foot[0] - hx;
        let dy = self.position[1] - foot[1];
        let dz = foot[2] - hz;
        DetMath::sqrt(math, dx * dx + dy * dy + dz * dz)
    }

    fn hold_turn(&mut self, params: &WalkerGaitParams, dt: f32, turned: bool) -> bool {
        if turned {
            self.turn_hold = params.settle_period;
            return true;
        }
        let held = self.turn_hold > 0.0;
        self.turn_hold = det_max(self.turn_hold - dt, 0.0);
        held
    }

    fn lift_leg(&mut self, params: &WalkerGaitParams, i: usize, report: &mut StepReport) {
        let was_planted = self.feet[i].planted;
        self.swinging[i] = true;
        self.swing_progress[i] = 0.0;
        self.swing_start[i] = 0.0;
        self.swing_lift_eff[i] = params.swing_lift;
        if matches!(self.foot_modes[i], FootMode::Pattern | FootMode::Hanging) {
            self.lift_off[i] = self.feet[i].position;
            if was_planted {
                report.push_event(FootStepEvent {
                    leg: i as u8,
                    kind: FootEventKind::LiftOff,
                    position: self.feet[i].position,
                    normal: self.feet[i].normal,
                    layer: self.feet[i].layer,
                    impact_speed: 0.0,
                    foot_radius: params.contacts.foot_radius[i],
                });
            }
        }
    }

    fn lift_group(
        &mut self,
        params: &WalkerGaitParams,
        schedule: &Schedule,
        group: usize,
        report: &mut StepReport,
    ) {
        for i in 0..self.leg_count() {
            if usize::from(schedule.group[i]) == group {
                self.lift_leg(params, i, report);
            }
        }
    }

    fn progress_from_schedule(&mut self, schedule: &Schedule) {
        let beat = usize::from(self.beat).min(schedule.groups - 1);
        for i in 0..self.leg_count() {
            self.swing_progress[i] = if self.swinging[i] {
                self.arc_progress(schedule, i, beat, self.phase)
            } else {
                0.0
            };
        }
    }

    fn arc_progress(&self, schedule: &Schedule, i: usize, beat: usize, phase: f32) -> f32 {
        let scheduled = schedule.swing_progress(i, beat, phase).unwrap_or(1.0);
        self.arc_of(i, scheduled)
    }

    fn arc_of(&self, i: usize, scheduled: f32) -> f32 {
        let start = self.swing_start[i];
        if start > 0.0 {
            det_clamp((scheduled - start) / (1.0 - start), 0.0, 1.0)
        } else {
            scheduled
        }
    }

    fn scheduled_swing(&self, i: usize) -> f32 {
        let start = self.swing_start[i];
        let arc = self.swing_progress[i];
        if start > 0.0 {
            det_min(start + arc * (1.0 - start), 1.0)
        } else {
            arc
        }
    }

    fn refresh_report<M: DetMath + ?Sized>(&mut self, math: &M) {
        let legs = self.leg_count();
        let schedule = Schedule::of(&self.pattern);
        let beat = usize::from(self.beat).min(schedule.groups - 1);
        self.swing_a = beat == usize::from(schedule.group[0]);
        if !self.blending {
            for i in 0..legs {
                self.foot_phase[i] = schedule.foot_phase(i, beat, self.phase);
            }
        }
        let mut points = [[0.0_f32; 2]; MAX_LEGS];
        let mut n = 0;
        let mut layer_min = u32::MAX;
        for foot in &self.feet[..legs] {
            if foot.planted {
                points[n] = [foot.position[0], foot.position[2]];
                n += 1;
                if foot.layer < layer_min {
                    layer_min = foot.layer;
                }
            }
        }
        if n > 0 {
            self.layer = layer_min;
        }
        self.stability_margin = if n == 0 {
            NO_SUPPORT_MARGIN
        } else {
            support_margin(math, &points[..n], [self.position[0], self.position[2]])
        };
    }
}

impl StateHash for WalkerGaitState {
    fn hash_into(&self, mix: &mut Mix) {
        let legs = self.leg_count();
        self.position.hash_into(mix);
        self.yaw.hash_into(mix);
        self.yaw_rate.hash_into(mix);
        self.velocity.hash_into(mix);
        self.phase.hash_into(mix);
        self.swing_a.hash_into(mix);
        self.power_lost.hash_into(mix);
        self.airborne.hash_into(mix);
        mix.u64(u64::from(self.layer));
        for foot in &self.feet[..legs] {
            foot.hash_into(mix);
        }
        self.mode.hash_into(mix);
        mix.u64(u64::from(self.replants));
        self.settled.hash_into(mix);
        mix.u64(u64::from(self.refused));
        mix.u64(u64::from(self.forced_steps));
        for fm in &self.foot_modes[..legs] {
            fm.hash_into(mix);
        }
        mix.u64(u64::from(self.legs));
        mix.u64(u64::from(self.beat));
        self.pattern.hash_into(mix);
        mix.u64(u64::from(self.pattern_index));
        self.blending.hash_into(mix);
        self.blend.hash_into(mix);
        for &fp in &self.foot_phase[..legs] {
            fp.hash_into(mix);
        }
        self.stability_margin.hash_into(mix);
        self.body_height_target.hash_into(mix);
        self.pitch.hash_into(mix);
        self.roll.hash_into(mix);
        self.pitch_rate.hash_into(mix);
        self.roll_rate.hash_into(mix);
        self.attitude.hash_into(mix);
        for lo in &self.lift_off[..legs] {
            lo.hash_into(mix);
        }
        self.swing_heading.hash_into(mix);
        for &fp in &self.forced_phase[..legs] {
            fp.hash_into(mix);
        }
        for &sw in &self.swinging[..legs] {
            sw.hash_into(mix);
        }
        for &sp in &self.swing_progress[..legs] {
            sp.hash_into(mix);
        }
        for &ss in &self.swing_start[..legs] {
            ss.hash_into(mix);
        }
        for lh in &self.leg_heading[..legs] {
            lh.hash_into(mix);
        }
        self.blend_from.hash_into(mix);
        self.cycle.hash_into(mix);
        for &sf in &self.swing_floor[..legs] {
            sf.hash_into(mix);
        }
        for &sg in &self.swing_grounded[..legs] {
            sg.hash_into(mix);
        }
        for &sl in &self.swing_lift_eff[..legs] {
            sl.hash_into(mix);
        }
        self.turn_hold.hash_into(mix);
    }
}

impl DetState for WalkerGaitState {
    const STATE_TAG: [u8; 8] = *b"gwstate\0";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        let legs = self.leg_count();
        w.u8(self.legs);
        for v in self.position {
            w.f32(v);
        }
        w.f32(self.yaw);
        w.f32(self.yaw_rate);
        for v in self.velocity {
            w.f32(v);
        }
        w.f32(self.phase);
        w.bool(self.swing_a);
        w.bool(self.power_lost);
        w.bool(self.airborne);
        w.u32(self.layer);
        for foot in &self.feet[..legs] {
            foot.save(w);
        }
        self.mode.save(w);
        w.u32(self.replants);
        w.bool(self.settled);
        w.u32(self.refused);
        w.u32(self.forced_steps);
        for fm in &self.foot_modes[..legs] {
            fm.save(w);
        }
        w.u8(self.beat);
        self.pattern.save(w);
        w.u8(self.pattern_index);
        w.bool(self.blending);
        w.f32(self.blend);
        for &fp in &self.foot_phase[..legs] {
            w.f32(fp);
        }
        w.f32(self.stability_margin);
        w.f32(self.body_height_target);
        w.f32(self.pitch);
        w.f32(self.roll);
        w.f32(self.pitch_rate);
        w.f32(self.roll_rate);
        for v in self.attitude {
            w.f32(v);
        }
        for lo in &self.lift_off[..legs] {
            for v in *lo {
                w.f32(v);
            }
        }
        w.f32(self.swing_heading[0]);
        w.f32(self.swing_heading[1]);
        for &fp in &self.forced_phase[..legs] {
            w.f32(fp);
        }
        for &sw in &self.swinging[..legs] {
            w.bool(sw);
        }
        for &sp in &self.swing_progress[..legs] {
            w.f32(sp);
        }
        for &ss in &self.swing_start[..legs] {
            w.f32(ss);
        }
        for lh in &self.leg_heading[..legs] {
            w.f32(lh[0]);
            w.f32(lh[1]);
        }
        self.blend_from.save(w);
        w.f32(self.cycle);
        for &sf in &self.swing_floor[..legs] {
            w.f32(sf);
        }
        for &sg in &self.swing_grounded[..legs] {
            w.bool(sg);
        }
        for &sl in &self.swing_lift_eff[..legs] {
            w.f32(sl);
        }
        w.f32(self.turn_hold);
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let legs = r.u8()?;
        let n = usize::from(legs);
        if n == 0 || n > MAX_LEGS {
            return Err(DetStateError::BadValue {
                detail: format!("WalkerGaitState leg count {legs} out of range 1..={MAX_LEGS}"),
            });
        }
        let position = [r.f32()?, r.f32()?, r.f32()?];
        let yaw = r.f32()?;
        let yaw_rate = r.f32()?;
        let velocity = [r.f32()?, r.f32()?, r.f32()?];
        let phase = r.f32()?;
        let swing_a = r.bool()?;
        let power_lost = r.bool()?;
        let airborne = r.bool()?;
        let layer = r.u32()?;
        let mut feet = [FootTarget::default(); MAX_LEGS];
        for slot in feet.iter_mut().take(n) {
            *slot = FootTarget::load(r)?;
        }
        let mode = GaitMode::load(r)?;
        let replants = r.u32()?;
        let settled = r.bool()?;
        let refused = r.u32()?;
        let forced_steps = r.u32()?;
        let mut foot_modes = [FootMode::Pattern; MAX_LEGS];
        for slot in foot_modes.iter_mut().take(n) {
            *slot = FootMode::load(r)?;
        }
        let beat = r.u8()?;
        let pattern = GaitPattern::load(r)?;
        let pattern_index = r.u8()?;
        let blending = r.bool()?;
        let blend = r.f32()?;
        let mut foot_phase = [0.0; MAX_LEGS];
        for slot in foot_phase.iter_mut().take(n) {
            *slot = r.f32()?;
        }
        let stability_margin = r.f32()?;
        let body_height_target = r.f32()?;
        let pitch = r.f32()?;
        let roll = r.f32()?;
        let pitch_rate = r.f32()?;
        let roll_rate = r.f32()?;
        let attitude = [r.f32()?, r.f32()?, r.f32()?, r.f32()?];
        let mut lift_off = [[0.0; 3]; MAX_LEGS];
        for slot in lift_off.iter_mut().take(n) {
            *slot = [r.f32()?, r.f32()?, r.f32()?];
        }
        let swing_heading = [r.f32()?, r.f32()?];
        let mut forced_phase = [0.0; MAX_LEGS];
        for slot in forced_phase.iter_mut().take(n) {
            *slot = r.f32()?;
        }
        let mut swinging = [false; MAX_LEGS];
        for slot in swinging.iter_mut().take(n) {
            *slot = r.bool()?;
        }
        let mut swing_progress = [0.0; MAX_LEGS];
        for slot in swing_progress.iter_mut().take(n) {
            *slot = r.f32()?;
        }
        let mut swing_start = [0.0; MAX_LEGS];
        for slot in swing_start.iter_mut().take(n) {
            *slot = r.f32()?;
        }
        let mut leg_heading = [[0.0; 2]; MAX_LEGS];
        for slot in leg_heading.iter_mut().take(n) {
            *slot = [r.f32()?, r.f32()?];
        }
        let blend_from = GaitPattern::load(r)?;
        let cycle = r.f32()?;
        let mut swing_floor = [0.0; MAX_LEGS];
        for slot in swing_floor.iter_mut().take(n) {
            *slot = r.f32()?;
        }
        let mut swing_grounded = [false; MAX_LEGS];
        for slot in swing_grounded.iter_mut().take(n) {
            *slot = r.bool()?;
        }
        let mut swing_lift_eff = [0.0; MAX_LEGS];
        for slot in swing_lift_eff.iter_mut().take(n) {
            *slot = r.f32()?;
        }
        let turn_hold = r.f32()?;
        let state = Self {
            position,
            yaw,
            yaw_rate,
            velocity,
            phase,
            swing_a,
            power_lost,
            airborne,
            layer,
            feet,
            mode,
            replants,
            settled,
            refused,
            forced_steps,
            foot_modes,
            legs,
            beat,
            pattern,
            pattern_index,
            blending,
            blend,
            foot_phase,
            stability_margin,
            body_height_target,
            pitch,
            roll,
            pitch_rate,
            roll_rate,
            attitude,
            lift_off,
            swing_heading,
            forced_phase,
            swinging,
            swing_progress,
            swing_start,
            leg_heading,
            blend_from,
            cycle,
            swing_floor,
            swing_grounded,
            swing_lift_eff,
            turn_hold,
        };
        state.validate().map_err(|_| DetStateError::BadValue {
            detail: "invalid WalkerGaitState".into(),
        })?;
        Ok(state)
    }
}

/// Fixed-capacity, allocation-free report returned by every gait step.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StepReport {
    /// Number of valid entries in `events`.
    pub event_count: u8,
    /// Foot lift-off, touchdown, and stomp events emitted during this step.
    pub events: [FootStepEvent; MAX_STEP_EVENTS],
    /// True if all feet replanted at neutral during this step.
    pub replanted: bool,
    /// Forced out-of-phase reach steps started during this step.
    pub forced_this_step: u8,
    /// Foothold refusals counted during this step.
    pub refused_this_step: u8,
    /// True if the walker launched a jump on this step.
    pub jumped: bool,
    /// True if an airborne walker touched back down on this step.
    pub landed: bool,
    /// Vertical impact speed on landing (m/s; `0.0` when `!landed`).
    pub landing_speed: f32,
}

impl Default for StepReport {
    fn default() -> Self {
        Self {
            event_count: 0,
            events: [FootStepEvent {
                leg: 0,
                kind: FootEventKind::LiftOff,
                position: [0.0; 3],
                normal: UP,
                layer: 0,
                impact_speed: 0.0,
                foot_radius: 0.0,
            }; MAX_STEP_EVENTS],
            replanted: false,
            forced_this_step: 0,
            refused_this_step: 0,
            jumped: false,
            landed: false,
            landing_speed: 0.0,
        }
    }
}

impl StepReport {
    /// Slice of foot events emitted during this step.
    #[must_use]
    pub fn events(&self) -> &[FootStepEvent] {
        &self.events[..usize::from(self.event_count).min(MAX_STEP_EVENTS)]
    }

    fn push_event(&mut self, event: FootStepEvent) {
        let idx = usize::from(self.event_count);
        if idx < MAX_STEP_EVENTS {
            self.events[idx] = event;
            self.event_count = (idx + 1) as u8;
        }
    }
}

impl StateHash for StepReport {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.event_count));
        for ev in self.events() {
            ev.hash_into(mix);
        }
        self.replanted.hash_into(mix);
        mix.u64(u64::from(self.forced_this_step));
        mix.u64(u64::from(self.refused_this_step));
        self.jumped.hash_into(mix);
        self.landed.hash_into(mix);
        self.landing_speed.hash_into(mix);
    }
}

/// Deterministic legged gait stepper parameterized by [`Mode`] and [`DetMath`].
#[derive(Clone, Copy, Debug)]
pub struct WalkerGaitStepper<M: DetMath = PinnedLibm> {
    /// Execution mode ([`Mode::Strict`] enforces IEEE default FP environment).
    pub mode: Mode,
    /// Deterministic math provider for trig, `atan2`, `exp`, and `sqrt`.
    pub math: M,
}

impl Default for WalkerGaitStepper<PinnedLibm> {
    fn default() -> Self {
        Self::strict(PinnedLibm)
    }
}

impl<M: DetMath> WalkerGaitStepper<M> {
    /// Create a stepper with explicit `mode` and `math` provider.
    #[inline]
    #[must_use]
    pub const fn new(mode: Mode, math: M) -> Self {
        Self { mode, math }
    }

    /// Create a [`Mode::Strict`] stepper using `math`.
    #[inline]
    #[must_use]
    pub const fn strict(math: M) -> Self {
        Self {
            mode: Mode::Strict,
            math,
        }
    }

    /// Create a [`Mode::Fast`] stepper using `math`.
    #[inline]
    #[must_use]
    pub const fn fast(math: M) -> Self {
        Self {
            mode: Mode::Fast,
            math,
        }
    }

    /// Construct a walker at rest in integrating mode, planting every foot at neutral (or its best
    /// ring foothold) and initializing body height and tilt from the feet.
    pub fn at_rest(
        &self,
        params: &WalkerGaitParams,
        position: [f32; 3],
        yaw: f32,
        ground: &impl GaitGround,
    ) -> Result<WalkerGaitState, GaitError> {
        let _fp = self.mode.enter_step();
        params.validate()?;
        if position.iter().any(|x| !x.is_finite()) || !yaw.is_finite() {
            return Err(GaitError::Input);
        }
        let mut state = WalkerGaitState::blank(params, position, wrap_yaw(yaw), GaitMode::Integrating, 0.0);
        let frame = Frame::of(&self.math, params.forward_axis, state.yaw);
        plant_neutral(&self.math, params, &mut state, frame, ground)?;
        state.follow_stance(&self.math, params, None);
        state.follow_attitude(&self.math, params, frame, LeanInput::default(), None);
        state.refresh_report(&self.math);
        state.validate()?;
        Ok(state)
    }

    /// Construct a walker at rest in driven mode under a host-supplied [`WalkerBody`].
    pub fn at_rest_driven(
        &self,
        params: &WalkerGaitParams,
        body: WalkerBody,
        ground: &impl GaitGround,
    ) -> Result<WalkerGaitState, GaitError> {
        let _fp = self.mode.enter_step();
        params.validate()?;
        if !body.is_finite() {
            return Err(GaitError::Input);
        }
        let speed = ground_speed(&self.math, body.velocity).map_err(|_| GaitError::Input)?;
        let mut state = WalkerGaitState::blank(params, body.position, body.yaw, GaitMode::Driven, speed);
        state.adopt(body);
        let frame = Frame::of(&self.math, params.forward_axis, state.yaw);
        plant_neutral(&self.math, params, &mut state, frame, ground)?;
        state.follow_stance(&self.math, params, None);
        let lean = LeanInput {
            throttle: det_clamp(body.throttle, -1.0, 1.0),
            strafe: det_clamp(body.strafe, -1.0, 1.0),
            aim: det_clamp(body.aim, -1.0, 1.0),
        };
        state.follow_attitude(&self.math, params, frame, lean, None);
        state.refresh_report(&self.math);
        state.validate()?;
        Ok(state)
    }

    /// Advance one integrating lockstep tick: moves the body from `input`, places feet on `ground`,
    /// updates body height and tilt from the feet, and returns a zero-allocation [`StepReport`].
    pub fn step(
        &self,
        params: &WalkerGaitParams,
        state: &mut WalkerGaitState,
        input: WalkerInput,
        dt: f32,
        ground: &impl GaitGround,
    ) -> Result<StepReport, GaitError> {
        let _span = tracing::trace_span!("gait_step", legs = state.leg_count()).entered();
        let _fp = self.mode.enter_step();
        if state.power_lost {
            return Ok(StepReport::default());
        }
        if !dt.is_finite() || !input.is_finite() {
            return Err(GaitError::Input);
        }
        if dt <= 0.0 {
            return Ok(StepReport::default());
        }
        let mut next = *state;
        check_pair(params, &next)?;
        let mut report = StepReport::default();
        let refused_before = next.refused;
        let forced_before = next.forced_steps;

        let clamped_input = WalkerInput {
            forward: det_clamp(input.forward, -1.0, 1.0),
            strafe: det_clamp(input.strafe, -1.0, 1.0),
            steer: det_clamp(input.steer, -1.0, 1.0),
            aim: det_clamp(input.aim, -1.0, 1.0),
            jump: input.jump,
            turbo: input.turbo,
            crouch: input.crouch,
            performance: det_clamp(input.performance, 0.0, 1.0),
        };

        let turned = advance_body(
            &self.math,
            params,
            &mut next,
            clamped_input,
            dt,
            ground,
            &mut report,
        )?;
        let frame = Frame::of(&self.math, params.forward_axis, next.yaw);
        let lean = LeanInput {
            throttle: clamped_input.forward,
            strafe: clamped_input.strafe,
            aim: clamped_input.aim,
        };
        if next.mode != GaitMode::Integrating {
            next.mode = GaitMode::Integrating;
            replant(&self.math, params, &mut next, frame, lean, ground)?;
            report.replanted = true;
        } else if next.airborne {
            hang_all_feet(&self.math, params, &mut next, frame, lean, dt);
        } else {
            step_feet(
                &self.math,
                params,
                &mut next,
                frame,
                lean,
                dt,
                turned,
                ground,
                &mut report,
            )?;
        }
        next.refresh_report(&self.math);
        next.validate()?;
        report.refused_this_step = next
            .refused
            .saturating_sub(refused_before)
            .min(u32::from(u8::MAX)) as u8;
        report.forced_this_step = next
            .forced_steps
            .saturating_sub(forced_before)
            .min(u32::from(u8::MAX)) as u8;
        *state = next;
        Ok(report)
    }

    /// Advance one driven lockstep tick: copies `body` XZ/yaw/velocity, places feet on `ground`,
    /// updates body height and tilt from the feet, and emits footstep events.
    pub fn step_driven(
        &self,
        params: &WalkerGaitParams,
        state: &mut WalkerGaitState,
        body: WalkerBody,
        dt: f32,
        ground: &impl GaitGround,
    ) -> Result<StepReport, GaitError> {
        let _span = tracing::trace_span!("gait_step_driven", legs = state.leg_count()).entered();
        let _fp = self.mode.enter_step();
        if state.power_lost {
            return Ok(StepReport::default());
        }
        if !dt.is_finite() || !body.is_finite() {
            return Err(GaitError::Input);
        }
        if dt <= 0.0 {
            return Ok(StepReport::default());
        }
        ground_speed(&self.math, body.velocity).map_err(|_| GaitError::Input)?;
        let mut next = *state;
        check_pair(params, &next)?;
        let mut report = StepReport::default();
        let refused_before = next.refused;
        let forced_before = next.forced_steps;

        let dx = body.position[0] - next.position[0];
        let dz = body.position[2] - next.position[2];
        let jumped = dx * dx + dz * dz > params.step_length * params.step_length;
        let switched = next.mode != GaitMode::Driven;
        let turned = body.yaw != next.yaw;
        next.mode = GaitMode::Driven;
        next.adopt(body);
        let frame = Frame::of(&self.math, params.forward_axis, next.yaw);
        let lean = LeanInput {
            throttle: det_clamp(body.throttle, -1.0, 1.0),
            strafe: det_clamp(body.strafe, -1.0, 1.0),
            aim: det_clamp(body.aim, -1.0, 1.0),
        };
        if jumped || switched {
            next.position[1] = body.position[1];
            next.body_height_target = body.position[1];
            replant(&self.math, params, &mut next, frame, lean, ground)?;
            report.replanted = true;
        } else if next.airborne {
            hang_all_feet(&self.math, params, &mut next, frame, lean, dt);
        } else {
            step_feet(
                &self.math,
                params,
                &mut next,
                frame,
                lean,
                dt,
                turned,
                ground,
                &mut report,
            )?;
        }
        next.refresh_report(&self.math);
        next.validate()?;
        report.refused_this_step = next
            .refused
            .saturating_sub(refused_before)
            .min(u32::from(u8::MAX)) as u8;
        report.forced_this_step = next
            .forced_steps
            .saturating_sub(forced_before)
            .min(u32::from(u8::MAX)) as u8;
        *state = next;
        Ok(report)
    }

    /// Convenience helper combining [`Self::step`] with [`resolve_foot_contacts`] through
    /// [`DiscPushSolver`] in one deterministic call.
    #[expect(
        clippy::too_many_arguments,
        reason = "combined gait and disc-contact step forwards gait inputs and contact solver context"
    )]
    pub fn step_with_contacts(
        &self,
        params: &WalkerGaitParams,
        disc_params: &DiscPushParams,
        walker_id: EntityId,
        state: &mut WalkerGaitState,
        input: WalkerInput,
        dt: f32,
        ground: &impl GaitGround,
        targets: &mut [DiscBody],
        age_ticks: u64,
        foot_ids: Option<&[EntityId; MAX_LEGS]>,
        allow: &mut DiscAllow<'_>,
    ) -> Result<(StepReport, FootContactResult), GaitError>
    where
        M: Copy,
    {
        let report = self.step(params, state, input, dt, ground)?;
        let solver = DiscPushSolver::new(self.math);
        let contacts = resolve_foot_contacts(
            &solver,
            disc_params,
            &params.contacts,
            walker_id,
            state,
            report.events(),
            targets,
            age_ticks,
            foot_ids,
            allow,
        );
        Ok((report, contacts))
    }
}

/// Local horizontal basis axes of the walker body on XZ.
#[derive(Clone, Copy)]
pub(crate) struct Frame {
    pub right: [f32; 2],
    pub forward: [f32; 2],
}

impl Frame {
    pub fn of<M: DetMath + ?Sized>(math: &M, axis: ForwardAxis, yaw: f32) -> Self {
        let (sin, cos) = DetMath::sin_cos(math, yaw);
        match axis {
            ForwardAxis::NegZ => Self {
                right: [cos, -sin],
                forward: [-sin, -cos],
            },
            ForwardAxis::PosZ => Self {
                right: [cos, -sin],
                forward: [sin, cos],
            },
        }
    }
}

fn hip(position: [f32; 3], frame: Frame, offset: [f32; 2]) -> [f32; 2] {
    [
        position[0] + frame.right[0] * offset[0] + frame.forward[0] * offset[1],
        position[2] + frame.right[1] * offset[0] + frame.forward[1] * offset[1],
    ]
}

fn check_pair(params: &WalkerGaitParams, state: &WalkerGaitState) -> Result<(), GaitError> {
    params.validate()?;
    state.validate()?;
    if params.legs() != state.leg_count()
        || usize::from(state.pattern_index) >= usize::from(params.patterns.count)
    {
        return Err(GaitError::Pattern);
    }
    Ok(())
}

/// Integrate body yaw, horizontal velocity, jump/airborne dynamics, and slope blocking.
fn advance_body<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    input: WalkerInput,
    dt: f32,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<bool, GaitError> {
    let m = &params.motion;
    let perf = if m.scale_by_performance {
        input.performance
    } else {
        1.0
    };
    let turbo = if input.turbo { m.turbo_multiplier } else { 1.0 };
    let cur_speed = ground_speed(math, state.velocity)?;
    let top_fwd = det_max(m.forward_speed * perf * turbo, 1.0e-4);
    let speed_ratio = det_clamp(cur_speed / top_fwd, 0.0, 1.0);
    let omega_limit = (m.omega_spin + (m.omega_turn - m.omega_spin) * speed_ratio) * perf;
    let target_yaw_rate = input.steer * omega_limit;

    let yaw_before = state.yaw;
    let step_yaw_rate = |rate: f32, sub_dt: f32| -> f32 {
        if input.steer != 0.0 {
            if m.yaw_accel.is_finite() {
                let lim = m.yaw_accel * perf * sub_dt;
                rate + det_clamp(target_yaw_rate - rate, -lim, lim)
            } else {
                target_yaw_rate
            }
        } else if m.yaw_damp.is_finite() {
            let damp = det_min(m.yaw_damp * sub_dt, 1.0);
            rate + (0.0 - rate) * damp
        } else {
            0.0
        }
    };

    match m.integration {
        IntegrationRule::SemiImplicit => {
            state.yaw_rate = canon_zero(step_yaw_rate(state.yaw_rate, dt));
            let next_yaw = state.yaw + state.yaw_rate * dt;
            if !next_yaw.is_finite() {
                return Err(GaitError::State);
            }
            state.yaw = wrap_yaw(next_yaw);
        }
        IntegrationRule::Leapfrog => {
            let half_rate = step_yaw_rate(state.yaw_rate, 0.5 * dt);
            let next_yaw = state.yaw + half_rate * dt;
            if !next_yaw.is_finite() {
                return Err(GaitError::State);
            }
            state.yaw = wrap_yaw(next_yaw);
            state.yaw_rate = canon_zero(step_yaw_rate(half_rate, 0.5 * dt));
        }
    }
    let turned = state.yaw != yaw_before;

    let frame = Frame::of(math, params.forward_axis, state.yaw);
    let fwd_speed = if input.crouch {
        0.0
    } else if input.forward >= 0.0 {
        input.forward * m.forward_speed * perf * turbo
    } else {
        input.forward * m.reverse_speed * perf * turbo
    };
    let lat_speed = if input.crouch {
        0.0
    } else {
        input.strafe * m.strafe_speed * perf
    };
    let wish_vx = frame.forward[0] * fwd_speed + frame.right[0] * lat_speed;
    let wish_vz = frame.forward[1] * fwd_speed + frame.right[1] * lat_speed;

    let expected_floor = state.expected_floor(params);
    let current_ground = sample_ground(
        math,
        ground,
        state.position[0],
        state.position[2],
        expected_floor,
        params.ground_band,
    )?;
    let standing_steep = !state.airborne
        && m.block_steep_body
        && current_ground.is_some_and(|hit| surface_too_steep(math, params, hit.normal));

    // Jump impulse from grounded stance.
    if input.jump && !state.airborne && !input.crouch && !standing_steep && m.jump_velocity > 0.0 {
        state.velocity[1] = det_max(state.velocity[1], 0.0) + m.jump_velocity * perf;
        state.airborne = true;
        report.jumped = true;
    }

    let accel_for = |vx: f32, vz: f32| -> f32 {
        if state.airborne {
            m.acceleration * m.air_control * perf
        } else if m.braking > 0.0
            && (wish_vx * wish_vx + wish_vz * wish_vz <= 1.0e-8 || wish_vx * vx + wish_vz * vz < 0.0)
        {
            m.braking * perf
        } else {
            m.acceleration * perf
        }
    };

    let kick_vel = |vel: [f32; 3], sub_dt: f32| -> Result<[f32; 3], GaitError> {
        let mut v = vel;
        if !standing_steep {
            let dx = wish_vx - v[0];
            let dz = wish_vz - v[2];
            let delta = DetMath::sqrt(math, dx * dx + dz * dz);
            if !delta.is_finite() {
                return Err(GaitError::State);
            }
            if delta > 1.0e-8 {
                let a = accel_for(v[0], v[2]);
                let scale = det_min(a * sub_dt / delta, 1.0);
                v[0] += dx * scale;
                v[2] += dz * scale;
            }
        } else if let Some(hit) = current_ground {
            let (sx, sz) = strip_uphill(v[0], v[2], hit.normal);
            v[0] = sx + m.gravity * hit.normal[0] * sub_dt;
            v[2] = sz + m.gravity * hit.normal[2] * sub_dt;
        }
        if state.airborne {
            v[1] -= m.gravity * sub_dt;
            if m.fall_drag > 0.0 && v[1] < 0.0 {
                let speed3 = DetMath::sqrt(math, v[0] * v[0] + v[1] * v[1] + v[2] * v[2]);
                let drag = m.fall_drag * speed3 * (-v[1]) * sub_dt;
                v[1] = det_min(v[1] + drag, 0.0);
            }
        } else {
            v[1] = 0.0;
        }
        Ok(v)
    };

    let old_pos = state.position;
    match m.integration {
        IntegrationRule::SemiImplicit => {
            state.velocity = kick_vel(state.velocity, dt)?;
            state.position[0] += state.velocity[0] * dt;
            state.position[2] += state.velocity[2] * dt;
            if state.airborne {
                state.position[1] += state.velocity[1] * dt;
            }
        }
        IntegrationRule::Leapfrog => {
            let half_v = kick_vel(state.velocity, 0.5 * dt)?;
            state.position[0] += half_v[0] * dt;
            state.position[2] += half_v[2] * dt;
            if state.airborne {
                state.position[1] += half_v[1] * dt;
            }
            state.velocity = kick_vel(half_v, 0.5 * dt)?;
        }
    }

    // Slope/obstacle blocking on grounded horizontal motion.
    if !state.airborne && m.block_steep_body {
        let cur_y = current_ground.map_or(expected_floor, |h| h.y);
        for attempt in 0..2 {
            let probe = sample_ground_raw(
                math,
                ground,
                state.position[0],
                state.position[2],
                cur_y,
                params.ground_band,
            )?;
            let blocked_normal = probe.and_then(|hit| {
                let rise = hit.y - cur_y;
                let too_steep = rise > 1.0e-3 && surface_too_steep(math, params, hit.normal);
                let step_too_high = params.max_step_height.is_finite() && rise > params.max_step_height;
                let move_dx = state.position[0] - old_pos[0];
                let move_dz = state.position[2] - old_pos[2];
                let run = det_max(DetMath::sqrt(math, move_dx * move_dx + move_dz * move_dz), 1.0e-3);
                let climb_too_steep =
                    rise > 1.0e-3 && rise / run > params.max_slope && rise > params.max_step_height * 0.5;
                if too_steep || step_too_high || climb_too_steep {
                    Some(hit.normal)
                } else {
                    None
                }
            });
            let Some(normal) = blocked_normal else {
                break;
            };
            if attempt == 0 {
                let (vx, vz) = strip_uphill(state.velocity[0], state.velocity[2], normal);
                let unchanged =
                    (vx - state.velocity[0]).abs() < 1.0e-6 && (vz - state.velocity[2]).abs() < 1.0e-6;
                if unchanged {
                    state.velocity[0] = 0.0;
                    state.velocity[2] = 0.0;
                } else {
                    state.velocity[0] = vx;
                    state.velocity[2] = vz;
                }
                state.position[0] = old_pos[0] + state.velocity[0] * dt;
                state.position[2] = old_pos[2] + state.velocity[2] * dt;
            } else {
                state.velocity[0] = 0.0;
                state.velocity[2] = 0.0;
                state.position[0] = old_pos[0];
                state.position[2] = old_pos[2];
            }
        }
    }

    // Airborne landing detection against the ground below.
    if state.airborne {
        let foot_level = state.position[1] - params.clearance;
        if let Some(hit) = sample_ground(
            math,
            ground,
            state.position[0],
            state.position[2],
            foot_level,
            params.ground_band,
        )? && foot_level <= hit.y
            && state.velocity[1] <= 0.0
        {
            report.landed = true;
            report.landing_speed = -state.velocity[1];
            state.airborne = false;
            state.velocity[1] = 0.0;
            state.position[1] = hit.y + params.clearance;
            state.body_height_target = state.position[1];
        }
    }

    Ok(turned)
}

/// Remove the component of horizontal velocity pointing uphill against `normal`.
fn strip_uphill(vx: f32, vz: f32, normal: [f32; 3]) -> (f32, f32) {
    let horiz_sq = normal[0] * normal[0] + normal[2] * normal[2];
    if horiz_sq <= 1.0e-8 {
        return (vx, vz);
    }
    // Downhill direction on XZ is `(normal[0], normal[2])`; uphill is its negation.
    let dot = vx * normal[0] + vz * normal[2];
    if dot < 0.0 {
        let k = dot / horiz_sq;
        (vx - k * normal[0], vz - k * normal[2])
    } else {
        (vx, vz)
    }
}

/// While airborne, keep all feet hanging cleanly beneath their hips and ease attitude.
fn hang_all_feet<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    lean: LeanInput,
    dt: f32,
) {
    state.settled = false;
    state.body_height_target = state.position[1];
    for i in 0..state.leg_count() {
        state.swinging[i] = false;
        state.swing_progress[i] = 0.0;
        state.foot_modes[i] = FootMode::Hanging;
        state.feet[i] = FootTarget {
            position: state.hang_point(params, i, frame),
            planted: false,
            normal: UP,
            kind: FloorKind::Terrain,
            layer: state.layer,
            hit_id: FloorHitId::Terrain,
        };
    }
    state.follow_attitude(math, params, frame, lean, Some(dt));
}

fn replant<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    lean: LeanInput,
    ground: &impl GaitGround,
) -> Result<(), GaitError> {
    plant_neutral(math, params, state, frame, ground)?;
    state.phase = 0.0;
    state.beat = 0;
    state.swinging = [false; MAX_LEGS];
    state.swing_progress = [0.0; MAX_LEGS];
    state.swing_start = [0.0; MAX_LEGS];
    state.blending = false;
    state.blend = 0.0;
    state.pattern = params.patterns.patterns[usize::from(state.pattern_index)];
    state.swing_heading = [0.0; 2];
    state.leg_heading = [[0.0; 2]; MAX_LEGS];
    state.settled = true;
    state.replants = state.replants.saturating_add(1);
    state.follow_stance(math, params, None);
    state.follow_attitude(math, params, frame, lean, None);
    Ok(())
}

fn plant_neutral<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    ground: &impl GaitGround,
) -> Result<(), GaitError> {
    for i in 0..state.leg_count() {
        let neutral = hip(state.position, frame, params.hip_offsets[i]);
        let query = FootQuery {
            leg: i,
            frame,
            start: None,
            check_reach: false,
        };
        let found = choose_foothold(math, params, state, query, neutral, ground)?;
        state.foot_modes[i] = FootMode::Pattern;
        state.forced_phase[i] = 0.0;
        state.swing_lift_eff[i] = params.swing_lift;
        state.feet[i] = match found {
            Some((footing, _)) => footing.planted(),
            None => state.hang(params, i, frame),
        };
        state.lift_off[i] = state.feet[i].position;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared feet core passes math, params, state, frame, lean, dt, turn flag, ground and report"
)]
fn step_feet<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    lean: LeanInput,
    dt: f32,
    turned: bool,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<(), GaitError> {
    let speed = ground_speed(math, state.velocity)?;
    let walking = speed > params.idle_speed;
    let start_height = state.position[1];
    let turned = state.hold_turn(params, dt, turned);
    if walking {
        choose_pattern(params, state, speed);
    } else {
        settle_pattern(params, state);
    }
    let pattern_swinging = if !walking {
        settle_feet(math, params, state, frame, dt, turned, ground, report)?
    } else if state.blending {
        blend_feet(math, params, state, frame, speed, dt, ground, report)?;
        true
    } else {
        walk_feet(math, params, state, frame, speed, dt, ground, report)?;
        true
    };
    advance_forced(math, params, state, frame, dt, pattern_swinging, ground, report)?;
    enforce_reach(math, params, state, frame, (start_height, dt), report);
    state.follow_attitude(math, params, frame, lean, Some(dt));
    if state.foot_modes[..state.leg_count()].contains(&FootMode::Forced) {
        state.settled = false;
    }
    Ok(())
}

fn choose_pattern(params: &WalkerGaitParams, state: &mut WalkerGaitState, speed: f32) {
    if state.blending {
        return;
    }
    let current = usize::from(state.pattern_index).min(usize::from(params.patterns.count) - 1);
    let index = params.patterns.select(current, speed);
    let target = params.patterns.patterns[index];
    if index == usize::from(state.pattern_index) && target == state.pattern {
        return;
    }
    let schedule = Schedule::of(&state.pattern);
    let beat = usize::from(state.beat).min(schedule.groups - 1);
    state.cycle = schedule.cycle(beat, state.phase);
    let duty = schedule.duty;
    for i in 0..state.leg_count() {
        state.foot_phase[i] = if state.swinging[i] {
            let scheduled = state.scheduled_swing(i);
            det_min(duty + scheduled * schedule.swing, 1.0 - f32::EPSILON)
        } else {
            det_min(schedule.foot_phase(i, beat, state.phase), duty)
        };
    }
    state.pattern_index = index as u8;
    state.blend_from = state.pattern;
    state.blending = true;
    state.blend = 0.0;
}

fn settle_pattern(params: &WalkerGaitParams, state: &mut WalkerGaitState) {
    let index = usize::from(state.pattern_index).min(usize::from(params.patterns.count) - 1);
    let target = params.patterns.patterns[index];
    let legs = state.leg_count();
    if state.blending {
        for i in 0..legs {
            if state.swinging[i] {
                state.swinging[i] = false;
                state.swing_start[i] = 0.0;
                if matches!(state.foot_modes[i], FootMode::Pattern | FootMode::Hanging) {
                    state.foot_modes[i] = FootMode::Forced;
                    state.forced_phase[i] = det_min(state.swing_progress[i], 1.0 - f32::EPSILON);
                } else if state.foot_modes[i] == FootMode::Waiting {
                    state.foot_modes[i] = FootMode::Pattern;
                }
            }
        }
        state.blending = false;
        state.blend = 0.0;
        state.pattern = target;
        state.pattern_index = index as u8;
        let schedule = Schedule::of(&target);
        state.beat = schedule.locate(state.cycle).0 as u8;
        state.phase = 0.0;
        state.cycle = 0.0;
    } else if state.pattern != target && state.phase == 0.0 && !state.swinging[..legs].contains(&true) {
        state.pattern = target;
        state.pattern_index = index as u8;
        let schedule = Schedule::of(&target);
        state.beat = usize::from(state.beat).min(schedule.groups - 1) as u8;
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "steady walk step threads math, params, state, frame, speed, dt, ground and report"
)]
fn walk_feet<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    speed: f32,
    dt: f32,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<(), GaitError> {
    state.settled = false;
    let period = params.step_period_at_speed(speed);
    let progress = dt / period;
    if !progress.is_finite() || progress > 1.0 {
        return Err(GaitError::StepTooLarge);
    }
    let direction = [state.velocity[0] / speed, state.velocity[2] / speed];
    state.swing_heading = direction;
    let legs = state.leg_count();
    for heading in &mut state.leg_heading[..legs] {
        *heading = direction;
    }
    let schedule = Schedule::of(&state.pattern);
    let cycle_time = period / schedule.duty;
    let swing_duration = det_max(schedule.swing * cycle_time, 1.0e-3);
    let mut beat = usize::from(state.beat).min(schedule.groups - 1);
    let starting = state.phase == 0.0;
    let from_rest = starting && !state.swinging[..legs].contains(&true);
    let mut phase = state.phase + dt / (schedule.len[beat] * cycle_time);
    if starting {
        state.lift_group(params, &schedule, beat, report);
        if from_rest {
            for i in 0..legs {
                if state.swinging[i] {
                    continue;
                }
                if let Some(start) = schedule.swing_progress(i, beat, 0.0) {
                    state.lift_leg(params, i, report);
                    state.swing_start[i] = det_min(start, 1.0 - f32::EPSILON);
                }
            }
        }
    }
    let mut crossed = 0;
    while phase >= 1.0 {
        crossed += 1;
        if crossed > schedule.groups {
            return Err(GaitError::StepTooLarge);
        }
        land_finished(
            math,
            params,
            state,
            &schedule,
            frame,
            beat,
            1.0,
            swing_duration,
            ground,
            report,
        )?;
        let next = (beat + 1) % schedule.groups;
        phase = (phase - 1.0) * (schedule.len[beat] / schedule.len[next]);
        beat = next;
        state.lift_group(params, &schedule, beat, report);
    }
    state.beat = beat as u8;
    state.phase = canon_zero(phase);
    land_finished(
        math,
        params,
        state,
        &schedule,
        frame,
        beat,
        phase,
        swing_duration,
        ground,
        report,
    )?;
    state.progress_from_schedule(&schedule);
    place_feet(math, params, state, frame, false, ground)
}

#[expect(
    clippy::too_many_arguments,
    reason = "pattern blend step threads math, params, state, frame, speed, dt, ground and report"
)]
fn blend_feet<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    speed: f32,
    dt: f32,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<(), GaitError> {
    state.settled = false;
    let period = params.step_period_at_speed(speed);
    let progress = dt / period;
    if !progress.is_finite() || progress > 1.0 {
        return Err(GaitError::StepTooLarge);
    }
    let direction = [state.velocity[0] / speed, state.velocity[2] / speed];
    state.swing_heading = direction;
    let legs = state.leg_count();
    for heading in &mut state.leg_heading[..legs] {
        *heading = direction;
    }
    let from = state.blend_from;
    let target = params.patterns.patterns[usize::from(state.pattern_index)];
    let duty_now = from.duty_factor + (target.duty_factor - from.duty_factor) * state.blend;
    let advance = progress * duty_now;
    let blend = det_min(state.blend + advance, 1.0);
    let duty = from.duty_factor + (target.duty_factor - from.duty_factor) * blend;
    let swing_duration = det_max((1.0 - duty) * (period / det_max(duty, 1.0e-3)), 1.0e-3);
    let mut next_phase = [0.0_f32; MAX_LEGS];
    for (i, next) in next_phase.iter_mut().enumerate().take(legs) {
        let delta = offset_delta(from.phase_offset[i], target.phase_offset[i]);
        *next = state.foot_phase[i] + advance + delta * (blend - state.blend);
    }
    let was_swinging = state.swinging;
    for (i, &phase) in next_phase.iter().enumerate().take(legs) {
        if state.swinging[i] && phase >= 1.0 {
            land_leg(
                math,
                params,
                state,
                i,
                frame,
                swing_duration,
                false,
                ground,
                report,
            )?;
        }
    }
    for (i, &phase) in next_phase.iter().enumerate().take(legs) {
        let wrapped = phase >= 1.0;
        let phase = wrap_unit(phase);
        let scheduled = det_clamp((phase - duty) / (1.0 - duty), 0.0, 1.0);
        if state.swinging[i] {
            let u = det_clamp(state.arc_of(i, scheduled), state.swing_progress[i], 1.0);
            state.swing_progress[i] = u;
        } else {
            if !was_swinging[i] && wrapped {
                state.lift_leg(params, i, report);
                land_leg(
                    math,
                    params,
                    state,
                    i,
                    frame,
                    swing_duration,
                    false,
                    ground,
                    report,
                )?;
            }
            if phase >= duty && (wrapped || !was_swinging[i]) {
                state.lift_leg(params, i, report);
                state.swing_progress[i] = scheduled;
            }
        }
        state.foot_phase[i] = phase;
    }
    state.cycle = wrap_unit(state.cycle + advance);
    if blend >= 1.0 {
        finish_blend(
            math,
            params,
            state,
            &target,
            frame,
            swing_duration,
            ground,
            report,
        )?;
    } else {
        state.blend = blend;
        state.pattern = from.blend(&target, blend);
        let schedule = Schedule::of(&state.pattern);
        let (beat, phase) = schedule.locate(state.cycle);
        state.beat = beat as u8;
        state.phase = phase;
    }
    place_feet(math, params, state, frame, false, ground)
}

#[expect(
    clippy::too_many_arguments,
    reason = "finish_blend hands completed pattern transition back to beat schedule"
)]
fn finish_blend<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    target: &GaitPattern,
    frame: Frame,
    swing_duration: f32,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<(), GaitError> {
    state.blending = false;
    state.blend = 0.0;
    state.pattern = *target;
    let schedule = Schedule::of(target);
    let (beat, phase) = schedule.locate(state.cycle);
    state.cycle = 0.0;
    state.beat = beat as u8;
    state.phase = phase;
    let legs = state.leg_count();
    for i in 0..legs {
        if state.swinging[i] && schedule.swing_progress(i, beat, phase).is_none() {
            land_leg(
                math,
                params,
                state,
                i,
                frame,
                swing_duration,
                false,
                ground,
                report,
            )?;
        }
    }
    for i in 0..legs {
        if !state.swinging[i] && schedule.elapsed(i, beat, phase) <= 0.05 * schedule.swing {
            state.lift_leg(params, i, report);
        }
    }
    state.progress_from_schedule(&schedule);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "land_finished resolves all swings whose elapsed beat reached swing end"
)]
fn land_finished<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    schedule: &Schedule,
    frame: Frame,
    beat: usize,
    phase: f32,
    swing_duration: f32,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<(), GaitError> {
    let limit = if phase >= 1.0 {
        schedule.swing - EVENT_EPS
    } else {
        schedule.swing
    };
    for i in 0..state.leg_count() {
        if state.swinging[i] && schedule.elapsed(i, beat, phase) >= limit {
            land_leg(
                math,
                params,
                state,
                i,
                frame,
                swing_duration,
                false,
                ground,
                report,
            )?;
        }
    }
    Ok(())
}

fn touchdown_impact_speed(
    state: &WalkerGaitState,
    lift: f32,
    start_y: f32,
    target_y: f32,
    swing_duration: f32,
) -> f32 {
    let dur = det_max(swing_duration, 1.0e-3);
    let swing_down = det_max(0.0, (4.0 * lift + (start_y - target_y)) / dur);
    let body_down = det_max(0.0, -state.velocity[1]);
    canon_zero(swing_down + body_down)
}

#[expect(
    clippy::too_many_arguments,
    reason = "land_leg commits a leg's landing foothold and emits its touchdown or stomp event"
)]
fn land_leg<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    i: usize,
    frame: Frame,
    swing_duration: f32,
    is_forced: bool,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<(), GaitError> {
    let lift_used = state.swing_lift_eff[i];
    let start_y = state.lift_off[i][1];
    state.swinging[i] = false;
    state.swing_progress[i] = 0.0;
    state.swing_start[i] = 0.0;
    state.swing_lift_eff[i] = params.swing_lift;
    match state.foot_modes[i] {
        FootMode::Forced => {}
        FootMode::Waiting => state.foot_modes[i] = FootMode::Pattern,
        FootMode::Pattern | FootMode::Hanging => {
            state.feet[i] = match landing(math, params, state, i, frame, state.leg_heading[i], ground)? {
                Landing::Plant(footing) => {
                    state.foot_modes[i] = FootMode::Pattern;
                    let impact_speed =
                        touchdown_impact_speed(state, lift_used, start_y, footing.point[1], swing_duration);
                    let kind = if impact_speed >= params.contacts.stomp_min_speed {
                        FootEventKind::Stomp
                    } else if is_forced {
                        FootEventKind::ForcedTouchdown
                    } else {
                        FootEventKind::Touchdown
                    };
                    report.push_event(FootStepEvent {
                        leg: i as u8,
                        kind,
                        position: footing.point,
                        normal: footing.normal,
                        layer: footing.layer,
                        impact_speed,
                        foot_radius: params.contacts.foot_radius[i],
                    });
                    footing.planted()
                }
                Landing::Hold(footing) => {
                    state.refused = state.refused.saturating_add(1);
                    footing.planted()
                }
                Landing::Hang => state.hang(params, i, frame),
            };
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "idle settling threads math, params, state, frame, dt, turn flag, ground and report"
)]
fn settle_feet<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    dt: f32,
    turned: bool,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<bool, GaitError> {
    let legs = state.leg_count();
    if state.phase == 0.0 {
        for i in 0..legs {
            if state.swinging[i] && state.swing_progress[i] == 0.0 {
                state.swinging[i] = false;
            }
        }
    }
    let in_progress = state.phase > 0.0 || state.swinging[..legs].contains(&true);
    let swinging = in_progress || start_idle_swing(math, params, state, frame, turned, ground, report)?;
    if !swinging {
        state.settled = true;
        place_feet(math, params, state, frame, true, ground)?;
        return Ok(false);
    }
    let progress = dt / params.settle_period;
    if !progress.is_finite() || progress > 1.0 {
        return Err(GaitError::StepTooLarge);
    }
    let schedule = Schedule::of(&state.pattern);
    let beat = usize::from(state.beat).min(schedule.groups - 1);
    let mut phase = state.phase + progress * idle_clock_rate(math, params, state, &schedule, beat, progress);
    state.settled = false;
    if phase >= 1.0 {
        state.swing_heading = [0.0; 2];
        for i in 0..legs {
            if state.swinging[i] && schedule.elapsed(i, beat, 1.0) >= schedule.swing - EVENT_EPS {
                bend_heading(math, params, state, i, 1.0, progress);
            }
        }
        land_finished(
            math,
            params,
            state,
            &schedule,
            frame,
            beat,
            1.0,
            params.settle_period,
            ground,
            report,
        )?;
        // The sum can round up to 2.0 when a full settle period is added to a phase just below 1.0.
        phase = det_min(phase - 1.0, 1.0f32.next_down());
        let next = (beat + 1) % schedule.groups;
        state.beat = next as u8;
        if state.swinging[..legs].contains(&true) {
            shrink_headings(math, params, state, &schedule, (next, phase), progress);
            if group_due(math, params, state, &schedule, next, frame, turned, ground)? {
                for i in 0..legs {
                    if usize::from(schedule.group[i]) == next {
                        state.leg_heading[i] = [0.0; 2];
                    }
                }
                state.lift_group(params, &schedule, next, report);
            }
        } else if !start_idle_swing(math, params, state, frame, turned, ground, report)? {
            phase = 0.0;
            state.settled = true;
        }
    } else {
        let keep = (1.0 - phase) / (1.0 - state.phase);
        state.swing_heading = [state.swing_heading[0] * keep, state.swing_heading[1] * keep];
        shrink_headings(math, params, state, &schedule, (beat, phase), progress);
        land_finished(
            math,
            params,
            state,
            &schedule,
            frame,
            beat,
            phase,
            params.settle_period,
            ground,
            report,
        )?;
    }
    state.phase = canon_zero(phase);
    state.progress_from_schedule(&schedule);
    let at_rest = state.phase == 0.0 && state.settled;
    place_feet(math, params, state, frame, at_rest, ground)?;
    Ok(!at_rest)
}

fn shrink_headings<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    schedule: &Schedule,
    (beat, phase): (usize, f32),
    progress: f32,
) {
    for i in 0..state.leg_count() {
        if !state.swinging[i] {
            continue;
        }
        let after = state.arc_progress(schedule, i, beat, phase);
        bend_heading(math, params, state, i, after, progress);
    }
}

fn bend_heading<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    i: usize,
    after: f32,
    progress: f32,
) {
    let before = state.swing_progress[i];
    let keep = if after >= 1.0 || before >= 1.0 {
        0.0
    } else {
        (1.0 - after) / (1.0 - before)
    };
    let heading = state.leg_heading[i];
    let shift = landing_shift(math, params, heading);
    let allowed = bend_limit(params, progress);
    let least = if shift > allowed && shift > 0.0 {
        1.0 - allowed / shift
    } else {
        0.0
    };
    let factor = det_max(det_clamp(keep, 0.0, 1.0), least);
    state.leg_heading[i] = [heading[0] * factor, heading[1] * factor];
}

fn landing_shift<M: DetMath + ?Sized>(math: &M, params: &WalkerGaitParams, heading: [f32; 2]) -> f32 {
    DetMath::sqrt(math, heading[0] * heading[0] + heading[1] * heading[1]) * params.step_length * 0.5
}

fn bend_limit(params: &WalkerGaitParams, progress: f32) -> f32 {
    2.0 * params.step_length * det_max(progress, 0.0)
}

fn idle_clock_rate<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &WalkerGaitState,
    schedule: &Schedule,
    beat: usize,
    progress: f32,
) -> f32 {
    let allowed = bend_limit(params, progress);
    let mut rate = 1.0_f32;
    for i in 0..state.leg_count() {
        if !state.swinging[i] || !matches!(state.foot_modes[i], FootMode::Pattern | FootMode::Hanging) {
            continue;
        }
        let before = state.swing_progress[i];
        if before >= 1.0 {
            continue;
        }
        let start = state.swing_start[i];
        let late = if start > 0.0 { 1.0 - start } else { 1.0 };
        let slope = schedule.len[beat] / (schedule.swing * late);
        let bend = landing_shift(math, params, state.leg_heading[i]) * slope * progress / (1.0 - before);
        if bend > allowed {
            rate = det_min(rate, allowed / bend);
        }
    }
    if rate.is_finite() && rate > 0.0 { rate } else { 1.0 }
}

/// Compute effective parabolic swing lift, raised to clear any sampled intermediate ground peak
/// along the XZ chord between `start` and `target`.
fn effective_swing_lift<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &WalkerGaitState,
    start: [f32; 3],
    target: [f32; 3],
    ground: &impl GaitGround,
) -> Result<f32, GaitError> {
    let mut lift = params.swing_lift;
    let samples = usize::from(params.obstacle_probe_samples);
    if params.obstacle_clearance <= 0.0 || samples == 0 {
        return Ok(lift);
    }
    let expected = state.expected_floor(params);
    let max_obstacle_cap = det_max(start[1], target[1])
        + if params.max_step_height.is_finite() {
            params.max_step_height
        } else {
            params.ground_band
        }
        + params.swing_lift;
    let lift_cap = params.swing_lift
        + if params.max_step_height.is_finite() {
            params.max_step_height + params.obstacle_clearance
        } else {
            params.ground_band
        };
    let denom = (samples + 1) as f32;
    for k in 1..=samples {
        let t = k as f32 / denom;
        let px = start[0] + (target[0] - start[0]) * t;
        let pz = start[2] + (target[2] - start[2]) * t;
        let Some(hit) = sample_ground(math, ground, px, pz, expected, params.ground_band)? else {
            continue;
        };
        if hit.y > max_obstacle_cap {
            continue;
        }
        let chord_y = start[1] + (target[1] - start[1]) * t;
        let needed_height = hit.y + params.obstacle_clearance - chord_y;
        if needed_height > 0.0 {
            let weight = 4.0 * t * (1.0 - t);
            if weight > 1.0e-4 {
                let needed_lift = det_min(needed_height / weight, lift_cap);
                lift = det_max(lift, needed_lift);
            }
        }
    }
    Ok(lift)
}

fn place_feet<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    at_rest: bool,
    ground: &impl GaitGround,
) -> Result<(), GaitError> {
    let legs = state.leg_count();
    for i in 0..legs {
        if at_rest || !state.swinging[i] {
            stance(math, params, state, i, frame, ground)?;
        }
    }
    if at_rest {
        return Ok(());
    }
    for i in 0..legs {
        if !state.swinging[i] {
            continue;
        }
        match state.foot_modes[i] {
            FootMode::Forced => continue,
            FootMode::Waiting => {
                stance(math, params, state, i, frame, ground)?;
                continue;
            }
            FootMode::Pattern | FootMode::Hanging => {}
        }
        let u = state.swing_progress[i];
        let start = state.lift_off[i];
        state.feet[i] = match landing(math, params, state, i, frame, state.leg_heading[i], ground)? {
            Landing::Plant(footing) => {
                let lift = effective_swing_lift(math, params, state, start, footing.point, ground)?;
                state.swing_lift_eff[i] = lift;
                state.swing_floor[i] = start[1] + (footing.point[1] - start[1]) * u;
                state.swing_grounded[i] = true;
                FootTarget {
                    position: arc(start, footing.point, lift, u),
                    planted: false,
                    normal: footing.normal,
                    kind: footing.kind,
                    layer: footing.layer,
                    hit_id: footing.hit_id,
                }
            }
            Landing::Hold(footing) => footing.planted(),
            Landing::Hang => {
                state.swing_grounded[i] = false;
                state.swing_lift_eff[i] = params.swing_lift;
                FootTarget {
                    position: arc(start, state.hang_point(params, i, frame), params.swing_lift, u),
                    planted: false,
                    normal: UP,
                    kind: FloorKind::Terrain,
                    layer: state.layer,
                    hit_id: FloorHitId::Terrain,
                }
            }
        };
    }
    Ok(())
}

fn arc(start: [f32; 3], target: [f32; 3], lift: f32, u: f32) -> [f32; 3] {
    [
        start[0] + (target[0] - start[0]) * u,
        start[1] + (target[1] - start[1]) * u + 4.0 * u * (1.0 - u) * lift,
        start[2] + (target[2] - start[2]) * u,
    ]
}

fn stance<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    i: usize,
    frame: Frame,
    ground: &impl GaitGround,
) -> Result<(), GaitError> {
    match state.foot_modes[i] {
        FootMode::Forced => {}
        FootMode::Hanging => {
            state.feet[i] = FootTarget {
                position: state.hang_point(params, i, frame),
                planted: false,
                normal: UP,
                kind: FloorKind::Terrain,
                layer: state.layer,
                hit_id: FloorHitId::Terrain,
            };
        }
        FootMode::Pattern | FootMode::Waiting => {
            let [x, _, z] = state.feet[i].position;
            let expected = state.expected_floor(params);
            match sample_ground(math, ground, x, z, expected, params.ground_band)? {
                Some(hit) => {
                    let foot = &mut state.feet[i];
                    foot.position[1] = hit.y;
                    foot.normal = hit.normal;
                    foot.kind = hit.kind;
                    foot.layer = hit.layer;
                    foot.hit_id = hit.hit_id;
                    foot.planted = true;
                }
                None => state.feet[i] = state.hang(params, i, frame),
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "advance_forced resolves out-of-phase forced swings with ground queries and event output"
)]
fn advance_forced<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    dt: f32,
    pattern_swinging: bool,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<(), GaitError> {
    let progress = dt / params.settle_period;
    if !progress.is_finite() {
        return Err(GaitError::StepTooLarge);
    }
    for i in 0..state.leg_count() {
        if state.foot_modes[i] != FootMode::Forced {
            continue;
        }
        let nominal = nominal_landing(params, state, i, frame, state.swing_heading);
        let query = FootQuery {
            leg: i,
            frame,
            start: Some(state.lift_off[i]),
            check_reach: true,
        };
        let found = choose_foothold(math, params, state, query, nominal, ground)?;
        let phase = state.forced_phase[i] + progress;
        if phase >= 1.0 {
            let lift_used = state.swing_lift_eff[i];
            let start_y = state.lift_off[i][1];
            state.forced_phase[i] = 0.0;
            state.swing_lift_eff[i] = params.swing_lift;
            state.feet[i] = match found {
                Some((footing, _)) => {
                    state.foot_modes[i] = if pattern_swinging && state.swinging[i] {
                        FootMode::Waiting
                    } else {
                        FootMode::Pattern
                    };
                    let impact_speed = touchdown_impact_speed(
                        state,
                        lift_used,
                        start_y,
                        footing.point[1],
                        params.settle_period,
                    );
                    let kind = if impact_speed >= params.contacts.stomp_min_speed {
                        FootEventKind::Stomp
                    } else {
                        FootEventKind::ForcedTouchdown
                    };
                    report.push_event(FootStepEvent {
                        leg: i as u8,
                        kind,
                        position: footing.point,
                        normal: footing.normal,
                        layer: footing.layer,
                        impact_speed,
                        foot_radius: params.contacts.foot_radius[i],
                    });
                    footing.planted()
                }
                None => state.hang(params, i, frame),
            };
        } else {
            state.forced_phase[i] = canon_zero(phase);
            let (target, normal, kind, layer, hit_id, lift) = match found {
                Some((footing, _)) => {
                    let lift =
                        effective_swing_lift(math, params, state, state.lift_off[i], footing.point, ground)?;
                    (
                        footing.point,
                        footing.normal,
                        footing.kind,
                        footing.layer,
                        footing.hit_id,
                        lift,
                    )
                }
                None => (
                    state.hang_point(params, i, frame),
                    UP,
                    FloorKind::Terrain,
                    state.layer,
                    FloorHitId::Terrain,
                    params.swing_lift,
                ),
            };
            state.swing_lift_eff[i] = lift;
            let start_y = state.lift_off[i][1];
            state.swing_floor[i] = start_y + (target[1] - start_y) * phase;
            state.swing_grounded[i] = found.is_some();
            state.feet[i] = FootTarget {
                position: arc(state.lift_off[i], target, lift, phase),
                planted: false,
                normal,
                kind,
                layer,
                hit_id,
            };
        }
    }
    Ok(())
}

fn enforce_reach<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    ease: (f32, f32),
    report: &mut StepReport,
) {
    let legs = state.leg_count();
    for _ in 0..legs {
        state.follow_stance(math, params, Some(ease));
        let mut forced = false;
        for i in 0..legs {
            if state.feet[i].planted && state.reach(math, params, i, frame) > params.max_reach[i] {
                let foot = state.feet[i];
                state.foot_modes[i] = FootMode::Forced;
                state.forced_phase[i] = 0.0;
                state.lift_off[i] = foot.position;
                state.feet[i].planted = false;
                state.swing_floor[i] = foot.position[1];
                state.swing_grounded[i] = true;
                state.swing_lift_eff[i] = params.swing_lift;
                state.forced_steps = state.forced_steps.saturating_add(1);
                report.push_event(FootStepEvent {
                    leg: i as u8,
                    kind: FootEventKind::LiftOff,
                    position: foot.position,
                    normal: foot.normal,
                    layer: foot.layer,
                    impact_speed: 0.0,
                    foot_radius: params.contacts.foot_radius[i],
                });
                forced = true;
            }
        }
        if !forced {
            return;
        }
    }
    state.follow_stance(math, params, Some(ease));
}

fn start_idle_swing<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &mut WalkerGaitState,
    frame: Frame,
    turned: bool,
    ground: &impl GaitGround,
    report: &mut StepReport,
) -> Result<bool, GaitError> {
    let schedule = Schedule::of(&state.pattern);
    let first = usize::from(state.beat).min(schedule.groups - 1);
    for k in 0..schedule.groups {
        let group = (first + k) % schedule.groups;
        if group_due(math, params, state, &schedule, group, frame, turned, ground)? {
            state.beat = group as u8;
            state.swing_heading = [0.0; 2];
            for i in 0..state.leg_count() {
                if usize::from(schedule.group[i]) == group {
                    state.leg_heading[i] = [0.0; 2];
                }
            }
            state.lift_group(params, &schedule, group, report);
            return Ok(true);
        }
    }
    Ok(false)
}

#[expect(
    clippy::too_many_arguments,
    reason = "group_due checks every foot of one lift-off group against settle/turn thresholds"
)]
fn group_due<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &WalkerGaitState,
    schedule: &Schedule,
    group: usize,
    frame: Frame,
    turned: bool,
    ground: &impl GaitGround,
) -> Result<bool, GaitError> {
    let cos_limit = if turned {
        DetMath::sin_cos(math, params.turn_step_angle).1
    } else {
        1.0
    };
    let mut due = false;
    for i in 0..state.leg_count() {
        if usize::from(schedule.group[i]) == group {
            due |= off_neutral(math, params, state, frame, i, turned, cos_limit, ground)?;
        }
    }
    Ok(due)
}

#[expect(
    clippy::too_many_arguments,
    reason = "off_neutral evaluates distance, angle and candidate foothold availability for one foot"
)]
fn off_neutral<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &WalkerGaitState,
    frame: Frame,
    i: usize,
    turned: bool,
    cos_limit: f32,
    ground: &impl GaitGround,
) -> Result<bool, GaitError> {
    if state.swinging[i] {
        return Ok(false);
    }
    let neutral = hip(state.position, frame, params.hip_offsets[i]);
    let foot = state.feet[i].position;
    let mut query = FootQuery {
        leg: i,
        frame,
        start: Some(foot),
        check_reach: true,
    };
    match state.foot_modes[i] {
        FootMode::Forced | FootMode::Waiting => return Ok(false),
        FootMode::Hanging => {
            query.start = None;
            return Ok(choose_foothold(math, params, state, query, neutral, ground)?.is_some());
        }
        FootMode::Pattern => {}
    }
    let dx = foot[0] - neutral[0];
    let dz = foot[2] - neutral[1];
    let offset = DetMath::sqrt(math, dx * dx + dz * dz);
    let due = if turned {
        let ux = foot[0] - state.position[0];
        let uz = foot[2] - state.position[2];
        let vx = neutral[0] - state.position[0];
        let vz = neutral[1] - state.position[2];
        let dot = ux * vx + uz * vz;
        let mag = DetMath::sqrt(math, (ux * ux + uz * uz) * (vx * vx + vz * vz));
        offset > params.turn_step_distance || dot < cos_limit * mag
    } else {
        offset > params.settle_distance
    };
    if !due {
        return Ok(false);
    }
    Ok(
        match choose_foothold(math, params, state, query, neutral, ground)? {
            None => false,
            Some((_, true)) => true,
            Some((footing, false)) => {
                let fdx = footing.point[0] - foot[0];
                let fdz = footing.point[2] - foot[2];
                DetMath::sqrt(math, fdx * fdx + fdz * fdz) > params.settle_distance
            }
        },
    )
}

#[derive(Clone, Copy)]
struct Footing {
    point: [f32; 3],
    normal: [f32; 3],
    kind: FloorKind,
    layer: u32,
    hit_id: FloorHitId,
}

impl Footing {
    fn planted(self) -> FootTarget {
        FootTarget {
            position: self.point,
            planted: true,
            normal: self.normal,
            kind: self.kind,
            layer: self.layer,
            hit_id: self.hit_id,
        }
    }
}

enum Landing {
    Plant(Footing),
    Hold(Footing),
    Hang,
}

#[derive(Clone, Copy)]
struct FootQuery {
    leg: usize,
    frame: Frame,
    start: Option<[f32; 3]>,
    check_reach: bool,
}

fn nominal_landing(
    params: &WalkerGaitParams,
    state: &WalkerGaitState,
    i: usize,
    frame: Frame,
    direction: [f32; 2],
) -> [f32; 2] {
    let center = hip(state.position, frame, params.hip_offsets[i]);
    [
        center[0] + direction[0] * (params.step_length * 0.5),
        center[1] + direction[1] * (params.step_length * 0.5),
    ]
}

fn landing<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &WalkerGaitState,
    i: usize,
    frame: Frame,
    direction: [f32; 2],
    ground: &impl GaitGround,
) -> Result<Landing, GaitError> {
    let nominal = nominal_landing(params, state, i, frame, direction);
    let planted_start = state.foot_modes[i] != FootMode::Hanging;
    let start = state.lift_off[i];
    let query = FootQuery {
        leg: i,
        frame,
        start: planted_start.then_some(start),
        check_reach: true,
    };
    if let Some((footing, _)) = choose_foothold(math, params, state, query, nominal, ground)? {
        return Ok(Landing::Plant(footing));
    }
    if planted_start {
        let expected = state.expected_floor(params);
        if let Some(hit) = sample_ground(math, ground, start[0], start[2], expected, params.ground_band)? {
            return Ok(Landing::Hold(Footing {
                point: [start[0], hit.y, start[2]],
                normal: hit.normal,
                kind: hit.kind,
                layer: hit.layer,
                hit_id: hit.hit_id,
            }));
        }
    }
    Ok(Landing::Hang)
}

/// `[right, forward]` unit directions of the 8 ring search points in canonical search order.
const RING: [[f32; 2]; 8] = [
    [1.0, 0.0],
    [FRAC_1_SQRT_2, FRAC_1_SQRT_2],
    [0.0, 1.0],
    [-FRAC_1_SQRT_2, FRAC_1_SQRT_2],
    [-1.0, 0.0],
    [-FRAC_1_SQRT_2, -FRAC_1_SQRT_2],
    [0.0, -1.0],
    [FRAC_1_SQRT_2, -FRAC_1_SQRT_2],
];

fn choose_foothold<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &WalkerGaitState,
    query: FootQuery,
    nominal: [f32; 2],
    ground: &impl GaitGround,
) -> Result<Option<(Footing, bool)>, GaitError> {
    if let Some(footing) = try_foothold(math, params, state, query, nominal, ground)? {
        return Ok(Some((footing, true)));
    }
    let from = query.start.map_or(state.expected_floor(params), |s| s[1]);
    let (right, forward) = (query.frame.right, query.frame.forward);
    let mut best: Option<(u32, f32, Footing)> = None;
    for k in 0..params.foothold_candidates {
        let ring = k / 8 + 1;
        if best.is_some_and(|(found, _, _)| found < ring) {
            break;
        }
        let [a, b] = RING[(k % 8) as usize];
        let radius = params.foothold_spacing * ring as f32;
        let point = [
            nominal[0] + radius * (a * right[0] + b * forward[0]),
            nominal[1] + radius * (a * right[1] + b * forward[1]),
        ];
        if let Some(footing) = try_foothold(math, params, state, query, point, ground)? {
            let change = (footing.point[1] - from).abs();
            if best.is_none_or(|(_, least, _)| change < least) {
                best = Some((ring, change, footing));
            }
        }
    }
    Ok(best.map(|(_, _, footing)| (footing, false)))
}

fn try_foothold<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    state: &WalkerGaitState,
    query: FootQuery,
    [x, z]: [f32; 2],
    ground: &impl GaitGround,
) -> Result<Option<Footing>, GaitError> {
    let expected = state.expected_floor(params);
    let Some(hit) = sample_ground(math, ground, x, z, expected, params.ground_band)? else {
        return Ok(None);
    };
    let point = [x, hit.y, z];
    let steep_surface = surface_too_steep(math, params, hit.normal);
    let steep_step = query
        .start
        .is_some_and(|start| step_too_steep_or_high(math, params, start, point));
    let too_far = query.check_reach && {
        let [hx, hz] = hip(state.position, query.frame, params.hip_offsets[query.leg]);
        let dx = x - hx;
        let dy = state.position[1] - hit.y;
        let dz = z - hz;
        DetMath::sqrt(math, dx * dx + dy * dy + dz * dz) > params.max_reach[query.leg]
    };
    let low_ceiling = params.min_headroom > 0.0
        && ground
            .ceiling_over(x, z, hit.y)
            .is_some_and(|ceil| ceil - hit.y < params.min_headroom);
    if steep_surface || steep_step || too_far || low_ceiling {
        return Ok(None);
    }
    if let Some(FootholdHook(check)) = params.foothold_hook {
        let args = FootholdCheckArgs {
            leg: query.leg,
            point,
            normal: hit.normal,
            kind: hit.kind,
            layer: hit.layer,
            hit_id: hit.hit_id,
        };
        if !check(&args) {
            return Ok(None);
        }
    }
    Ok(Some(Footing {
        point,
        normal: hit.normal,
        kind: hit.kind,
        layer: hit.layer,
        hit_id: hit.hit_id,
    }))
}

fn surface_too_steep<M: DetMath + ?Sized>(math: &M, params: &WalkerGaitParams, n: [f32; 3]) -> bool {
    n[1] <= 0.0 || DetMath::sqrt(math, n[0] * n[0] + n[2] * n[2]) > params.max_slope * n[1]
}

fn step_too_steep_or_high<M: DetMath + ?Sized>(
    math: &M,
    params: &WalkerGaitParams,
    start: [f32; 3],
    target: [f32; 3],
) -> bool {
    let rise = (target[1] - start[1]).abs();
    if params.max_step_height.is_finite() && rise > params.max_step_height {
        return true;
    }
    let dx = target[0] - start[0];
    let dz = target[2] - start[2];
    let run = det_max(DetMath::sqrt(math, dx * dx + dz * dz), 1.0e-3);
    rise / run > params.max_slope
}

fn ground_speed<M: DetMath + ?Sized>(math: &M, velocity: [f32; 3]) -> Result<f32, GaitError> {
    let speed = DetMath::sqrt(math, velocity[0] * velocity[0] + velocity[2] * velocity[2]);
    if speed.is_finite() {
        Ok(speed)
    } else {
        Err(GaitError::State)
    }
}

fn sample_ground_raw<M: DetMath + ?Sized>(
    math: &M,
    ground: &impl GaitGround,
    x: f32,
    z: f32,
    expected: f32,
    band: f32,
) -> Result<Option<GaitGroundHit>, GaitError> {
    if !x.is_finite() || !z.is_finite() {
        return Err(GaitError::Floor);
    }
    let Some(hit) = ground.sample(x, z, expected, band) else {
        return Ok(None);
    };
    let n = hit.normal;
    let length = DetMath::sqrt(math, n[0] * n[0] + n[1] * n[1] + n[2] * n[2]);
    if !hit.y.is_finite() || !length.is_finite() || length <= 0.0 {
        return Err(GaitError::Floor);
    }
    let normal = if length == 1.0 {
        n
    } else {
        [n[0] / length, n[1] / length, n[2] / length]
    };
    Ok(Some(GaitGroundHit {
        y: hit.y,
        normal,
        kind: hit.kind,
        layer: hit.layer,
        hit_id: hit.hit_id,
    }))
}

fn sample_ground<M: DetMath + ?Sized>(
    math: &M,
    ground: &impl GaitGround,
    x: f32,
    z: f32,
    expected: f32,
    band: f32,
) -> Result<Option<GaitGroundHit>, GaitError> {
    let Some(hit) = sample_ground_raw(math, ground, x, z, expected, band)? else {
        return Ok(None);
    };
    if band.is_finite() && (hit.y - expected).abs() > band {
        return Ok(None);
    }
    Ok(Some(hit))
}

/// Wrap `yaw` into `(-PI, PI]` using exact bit-identical IEEE 754 `remainder`.
fn wrap_yaw(yaw: f32) -> f32 {
    let r = remainder(yaw, TAU);
    if r <= -PI { PI } else { canon_zero(r) }
}

/// Default leg count constant re-exported for six-leg tripod callers.
pub const DEFAULT_HEXAPOD_LEGS: usize = TRIPOD_LEGS;

#[cfg(test)]
mod settle_phase_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;

    #[test]
    fn settle_feet_at_max_sub_one_phase_and_full_settle_period_does_not_fail_state_validation() {
        let params = WalkerGaitParams::regia_hexapod();
        let stepper = WalkerGaitStepper::strict(crate::PinnedLibm);
        let ground = crate::gait::FlatGround::ZERO;
        let mut state = stepper.at_rest(&params, [0.0, 1.4, 0.0], 0.0, &ground).unwrap();
        // Place leg 1 far from neutral so the next group is due after beat 0 finishes, and set beat 0
        // swinging at the largest f32 strictly below 1.0.
        state.feet[1].position[0] += 1.0;
        state.phase = f32::from_bits(0x3f7fffff);
        state.swinging[0] = true;
        state.swing_progress[0] = 0.99;
        let res = stepper.step(
            &params,
            &mut state,
            WalkerInput::default(),
            params.settle_period,
            &ground,
        );
        assert!(res.is_ok(), "unexpected error: {res:?}");
    }
}

#[cfg(test)]
mod contact_radii_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::state::{DetReader, DetWriter};

    #[test]
    fn walker_gait_params_roundtrips_with_zero_filled_inactive_foot_radii() {
        let mut params = WalkerGaitParams::regia_hexapod();
        params.contacts = params.contacts.with_radii([0.45; 6], 0.0);
        assert!(params.validate().is_ok());
        let mut w = DetWriter::new();
        params.save(&mut w);
        let bytes = w.into_bytes().unwrap();
        let mut r = DetReader::new(&bytes, crate::state::DetReadLimits::DEFAULT).unwrap();
        let loaded = WalkerGaitParams::load(&mut r).expect("valid params must reload");
        assert_eq!(loaded.contacts.foot_radius[..6], [0.45; 6]);
    }
}
