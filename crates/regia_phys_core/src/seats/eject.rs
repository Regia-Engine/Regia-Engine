// SPDX-License-Identifier: MPL-2.0
//! Deterministic airborne ejection flight and landing (ADR-15582).
//!
//! Each tick of [`step_ejectee`] advances one [`EjectedBody`] in fixed scalar `f32` order:
//!
//! 1. **Gravity.** `v = (v.x + g.x * dt, v.y + g.y * dt, v.z + g.z * dt)`.
//! 2. **Drag.**
//!    - [`DragRule::None`][]: unchanged.
//!    - [`DragRule::QuadraticTerminalY`][]: when `v.y < 0`, `ratio = (-v.y) / terminal_speed`,
//!      `drag = gravity_mag * (ratio * ratio)`, `v.y = det_min(v.y + drag * dt, 0.0)`.
//!    - [`DragRule::Linear`][]: `factor = det_clamp(1.0 - coefficient * dt, 0.0, 1.0)`,
//!      `v = v.scale(factor)`.
//!    - [`DragRule::Hook`][]: `hooks.eject_drag(body, v, dt)`.
//! 3. **Air control.** Active when `air_control.enabled` and `v.y <= max_control_rise_speed`.
//!    Clamps `(wish_forward, wish_right)` to `[-1, 1]`, derives the horizontal basis `(fwd, right)`
//!    from `input.heading_yaw` (if set) or `body.rotation`, computes target horizontal velocity
//!    `target_h = fwd * (wf * forward_speed) + right * (wr * side_speed)` and moves `(v.x, v.z)`
//!    toward it by [`AirControlMode`].
//! 4. **Integrate.** `p_next = prev + v * dt` (component-wise `prev.c + v.c * dt`, never fused).
//! 5. **Roof constraint.** When `constrain_roof` is set, calls `world.constrain_roof(prev, &mut p_next, &mut v)`.
//! 6. **Counters.** `peak_y = det_max(peak_y, p_next.y)`, `airborne_ticks = airborne_ticks.saturating_add(1)`.
//! 7. **Floor / landing.** Queries `world.sample_floor(p_next.x, det_max(prev.y, p_next.y), p_next.z)`.
//!    Landing triggers when `airborne_ticks >= min_airborne_ticks`, `v.y <= max_landing_vy`, and
//!    `p_next.y <= floor.y + ground_snap_gap`. Steep slopes (`floor.normal[1] < min_normal_y`) either
//!    slide ([`SteepLandingRule::Slide`]) or land ([`SteepLandingRule::Land`]). On landing, impact
//!    speed and fall damage are computed, `p_next.y` snaps to `floor.y`, velocity updates per
//!    [`LandingStopRule`], and `body.phase` becomes [`EjecteePhase::Landed`].

use core::cell::RefCell;

use crate::det_math::DetMath;
use crate::float::{det_clamp, det_max, det_min};
use crate::geom::tris::StaticTriSet;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, TINY_SQ, Vec3};
use crate::modes::HookId;
use crate::motion::mesh_push::sweep_roofs;
use crate::mount::axis_quat;
use crate::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample, GroundRule};

use super::def::{
    CarrierId, DEFAULT_FORWARD_LOCAL, DEFAULT_RIGHT_LOCAL, OccupantId, SeatError, check, finite_quat,
    finite_vec,
};

/// Aerodynamic drag applied to an airborne ejectee.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DragRule {
    /// No aerodynamic drag (pure ballistic trajectory).
    None,
    /// Upward quadratic drag when falling (`v.y < 0`) that settles fall speed toward
    /// `terminal_speed`: `drag_y = gravity_mag * (|v.y| / terminal_speed)^2`, clamped so drag
    /// never reverses a fall into a climb on one step.
    QuadraticTerminalY {
        /// Asymptotic fall speed in m/s (`> 0`).
        terminal_speed: f32,
        /// Gravity magnitude in m/s^2 matched by drag at `terminal_speed` (`>= 0`).
        gravity_mag: f32,
    },
    /// Isotropic linear drag `v *= clamp(1 - coefficient * dt, 0, 1)`.
    Linear {
        /// Drag coefficient in 1/s (`>= 0`).
        coefficient: f32,
    },
    /// Ask [`EjectHooks::eject_drag`] for the post-drag velocity.
    Hook(HookId),
}

impl Default for DragRule {
    fn default() -> Self {
        Self::QuadraticTerminalY {
            terminal_speed: 12.0,
            gravity_mag: 9.81,
        }
    }
}

impl StateHash for DragRule {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::None => mix.u64(0),
            Self::QuadraticTerminalY {
                terminal_speed,
                gravity_mag,
            } => {
                mix.u64(1);
                terminal_speed.hash_into(mix);
                gravity_mag.hash_into(mix);
            }
            Self::Linear { coefficient } => {
                mix.u64(2);
                coefficient.hash_into(mix);
            }
            Self::Hook(h) => {
                mix.u64(3);
                mix.u64(u64::from(h.0));
            }
        }
    }
}

/// How horizontal air steering moves current velocity toward target horizontal velocity.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AirControlMode {
    /// Step toward the target horizontal velocity by at most `air_accel * dt` m/s (Euclidean cap).
    #[default]
    AccelCapped,
    /// Blend toward the target horizontal velocity by `factor = det_clamp(air_accel * dt, 0, 1)`
    /// per component: `v_h += (target_h - v_h) * factor`.
    LinearBlend,
}

impl StateHash for AirControlMode {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::AccelCapped => 0u64,
            Self::LinearBlend => 1u64,
        };
        mix.u64(tag);
    }
}

/// Horizontal steering parameters available to an airborne ejectee.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AirControlParams {
    /// Enable horizontal steering during flight.
    pub enabled: bool,
    /// Maximum vertical climb velocity (m/s) at which air steering is allowed. When `v.y` exceeds
    /// this threshold (such as the fast initial rise after ejection), steering is locked out.
    pub max_control_rise_speed: f32,
    /// Target horizontal speed along the forward axis, m/s (`>= 0`).
    pub forward_speed: f32,
    /// Target horizontal speed along the lateral axis (and reverse), m/s (`>= 0`).
    pub side_speed: f32,
    /// Steering acceleration in m/s^2 for [`AirControlMode::AccelCapped`], or blend rate in 1/s
    /// for [`AirControlMode::LinearBlend`] (`>= 0`).
    pub air_accel: f32,
    /// How velocity steps toward the desired horizontal velocity.
    pub mode: AirControlMode,
    /// Body-local forward axis (default `-Z`).
    pub forward_local: Vec3,
    /// Body-local right axis (default `+X`).
    pub right_local: Vec3,
}

impl Default for AirControlParams {
    fn default() -> Self {
        Self {
            enabled: true,
            max_control_rise_speed: 15.0,
            forward_speed: 16.0,
            side_speed: 8.0,
            air_accel: 12.0,
            mode: AirControlMode::AccelCapped,
            forward_local: DEFAULT_FORWARD_LOCAL,
            right_local: DEFAULT_RIGHT_LOCAL,
        }
    }
}

impl StateHash for AirControlParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.enabled.hash_into(mix);
        self.max_control_rise_speed.hash_into(mix);
        self.forward_speed.hash_into(mix);
        self.side_speed.hash_into(mix);
        self.air_accel.hash_into(mix);
        self.mode.hash_into(mix);
        self.forward_local.hash_into(mix);
        self.right_local.hash_into(mix);
    }
}

/// Behavior when an ejectee touches a floor steeper than [`LandingRule::min_normal_y`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SteepLandingRule {
    /// Stay airborne, clamp above the surface and project out velocity into the slope normal.
    #[default]
    Slide,
    /// Complete the landing on the steep surface anyway.
    Land,
}

impl StateHash for SteepLandingRule {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::Slide => 0u64,
            Self::Land => 1u64,
        };
        mix.u64(tag);
    }
}

/// Which velocity component defines `impact_speed` on landing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ImpactSpeedRule {
    /// Downward vertical speed `det_max(-v.y, 0.0)`.
    #[default]
    DownwardY,
    /// Speed into the floor normal `det_max(-v.dot(floor_normal), 0.0)`.
    AlongNormal,
    /// Full 3D speed `sqrt(v.x^2 + v.y^2 + v.z^2)`.
    TotalSpeed,
}

impl StateHash for ImpactSpeedRule {
    fn hash_into(&self, mix: &mut Mix) {
        let tag = match self {
            Self::DownwardY => 0u64,
            Self::AlongNormal => 1u64,
            Self::TotalSpeed => 2u64,
        };
        mix.u64(tag);
    }
}

/// Parameterized fall-damage formula evaluated at touchdown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FallDamageRule {
    /// Landing always reports `0.0` damage.
    None,
    /// `det_max(impact_speed - safe_speed, 0.0) * damage_per_mps`.
    Linear {
        /// Safe landing speed threshold in m/s (`>= 0`).
        safe_speed: f32,
        /// Damage per m/s above `safe_speed` (`>= 0`).
        damage_per_mps: f32,
    },
    /// Quadratic impact damage:
    /// `eff = det_max(impact_speed - safe_speed, 0.0)`;
    /// if `eff <= min_effective_speed` then `0.0`, else
    /// `raw = (eff * eff) * scale`, optionally `raw.floor()` when `round_floor` is true, then
    /// multiplied by `post_multiplier`.
    Quadratic {
        /// Initial speed allowance subtracted before scoring, m/s (`>= 0`).
        safe_speed: f32,
        /// Secondary dead-zone on `eff`, m/s (`>= 0`).
        min_effective_speed: f32,
        /// Quadratic coefficient (`>= 0`).
        scale: f32,
        /// Apply `f32::floor` to `(eff * eff) * scale` before `post_multiplier`.
        round_floor: bool,
        /// Post-rounding multiplier (`>= 0`).
        post_multiplier: f32,
    },
    /// Ask [`EjectHooks::fall_damage`].
    Hook(HookId),
}

impl Default for FallDamageRule {
    fn default() -> Self {
        Self::Linear {
            safe_speed: 10.0,
            damage_per_mps: 4.0,
        }
    }
}

impl StateHash for FallDamageRule {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::None => mix.u64(0),
            Self::Linear {
                safe_speed,
                damage_per_mps,
            } => {
                mix.u64(1);
                safe_speed.hash_into(mix);
                damage_per_mps.hash_into(mix);
            }
            Self::Quadratic {
                safe_speed,
                min_effective_speed,
                scale,
                round_floor,
                post_multiplier,
            } => {
                mix.u64(2);
                safe_speed.hash_into(mix);
                min_effective_speed.hash_into(mix);
                scale.hash_into(mix);
                round_floor.hash_into(mix);
                post_multiplier.hash_into(mix);
            }
            Self::Hook(h) => {
                mix.u64(3);
                mix.u64(u64::from(h.0));
            }
        }
    }
}

/// Velocity adjustment applied to an ejectee on the tick it lands.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum LandingStopRule {
    /// Zero vertical velocity (`v.y = 0.0`) and preserve horizontal velocity.
    #[default]
    StopVertical,
    /// Zero all three velocity components.
    StopAll,
    /// Zero vertical velocity and scale horizontal velocity by `factor` in `[0, 1]`.
    DampHorizontal {
        /// Horizontal retention factor in `[0, 1]`.
        factor: f32,
    },
}

impl StateHash for LandingStopRule {
    fn hash_into(&self, mix: &mut Mix) {
        match *self {
            Self::StopVertical => mix.u64(0),
            Self::StopAll => mix.u64(1),
            Self::DampHorizontal { factor } => {
                mix.u64(2);
                factor.hash_into(mix);
            }
        }
    }
}

/// Touchdown detection and landing response rules.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LandingRule {
    /// Minimum airborne ticks before touchdown can trigger (`>= 1` prevents same-tick launch landing).
    pub min_airborne_ticks: u32,
    /// Maximum vertical velocity (m/s) that counts as landing (default `0.0`: descending or level).
    pub max_landing_vy: f32,
    /// Height margin above the floor that snaps to ground, meters (`>= 0`).
    pub ground_snap_gap: f32,
    /// Minimum floor normal Y component considered walkable/landable, in `[0, 1]`.
    pub min_normal_y: f32,
    /// Action when contacting a surface steeper than `min_normal_y`.
    pub steep_rule: SteepLandingRule,
    /// How landing impact speed is measured.
    pub impact_speed_rule: ImpactSpeedRule,
    /// How landing damage is calculated.
    pub fall_damage: FallDamageRule,
    /// Velocity change applied on touchdown.
    pub stop_rule: LandingStopRule,
}

impl Default for LandingRule {
    fn default() -> Self {
        Self {
            min_airborne_ticks: 1,
            max_landing_vy: 0.0,
            ground_snap_gap: 0.05,
            min_normal_y: 0.4,
            steep_rule: SteepLandingRule::Slide,
            impact_speed_rule: ImpactSpeedRule::DownwardY,
            fall_damage: FallDamageRule::default(),
            stop_rule: LandingStopRule::StopVertical,
        }
    }
}

impl StateHash for LandingRule {
    fn hash_into(&self, mix: &mut Mix) {
        mix.u64(u64::from(self.min_airborne_ticks));
        self.max_landing_vy.hash_into(mix);
        self.ground_snap_gap.hash_into(mix);
        self.min_normal_y.hash_into(mix);
        self.steep_rule.hash_into(mix);
        self.impact_speed_rule.hash_into(mix);
        self.fall_damage.hash_into(mix);
        self.stop_rule.hash_into(mix);
    }
}

/// Complete flight and landing parameters for ejected occupants.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EjectFlightParams {
    /// World gravity acceleration vector, m/s^2 (default `(0, -9.81, 0)`).
    pub gravity: Vec3,
    /// Aerodynamic drag rule.
    pub drag: DragRule,
    /// Airborne steering parameters.
    pub air_control: AirControlParams,
    /// Run `SeatWorld::constrain_roof` on each airborne step.
    pub constrain_roof: bool,
    /// Touchdown detection and impact response rules.
    pub landing: LandingRule,
}

impl Default for EjectFlightParams {
    fn default() -> Self {
        Self {
            gravity: Vec3::new(0.0, -9.81, 0.0),
            drag: DragRule::default(),
            air_control: AirControlParams::default(),
            constrain_roof: true,
            landing: LandingRule::default(),
        }
    }
}

impl EjectFlightParams {
    /// Validate every constant in the flight and landing configuration.
    pub fn validate(&self) -> Result<(), SeatError> {
        check(
            finite_vec(self.gravity),
            "eject_flight.gravity",
            "bad_gravity",
            "gravity must be finite",
        )?;
        match self.drag {
            DragRule::None | DragRule::Hook(_) => {}
            DragRule::QuadraticTerminalY {
                terminal_speed,
                gravity_mag,
            } => {
                check(
                    terminal_speed.is_finite() && terminal_speed > 0.0,
                    "eject_flight.drag.terminal_speed",
                    "bad_drag",
                    "terminal_speed must be finite and > 0",
                )?;
                check(
                    gravity_mag.is_finite() && gravity_mag >= 0.0,
                    "eject_flight.drag.gravity_mag",
                    "bad_drag",
                    "gravity_mag must be finite and >= 0",
                )?;
            }
            DragRule::Linear { coefficient } => {
                check(
                    coefficient.is_finite() && coefficient >= 0.0,
                    "eject_flight.drag.coefficient",
                    "bad_drag",
                    "coefficient must be finite and >= 0",
                )?;
            }
        }
        let ac = &self.air_control;
        check(
            ac.max_control_rise_speed.is_finite(),
            "eject_flight.air_control.max_control_rise_speed",
            "bad_air_control",
            "max_control_rise_speed must be finite",
        )?;
        check(
            ac.forward_speed.is_finite() && ac.forward_speed >= 0.0,
            "eject_flight.air_control.forward_speed",
            "bad_air_control",
            "forward_speed must be finite and >= 0",
        )?;
        check(
            ac.side_speed.is_finite() && ac.side_speed >= 0.0,
            "eject_flight.air_control.side_speed",
            "bad_air_control",
            "side_speed must be finite and >= 0",
        )?;
        check(
            ac.air_accel.is_finite() && ac.air_accel >= 0.0,
            "eject_flight.air_control.air_accel",
            "bad_air_control",
            "air_accel must be finite and >= 0",
        )?;
        check(
            finite_vec(ac.forward_local) && ac.forward_local.length_squared() > TINY_SQ,
            "eject_flight.air_control.forward_local",
            "bad_axis",
            "forward_local must be finite and nonzero",
        )?;
        check(
            finite_vec(ac.right_local) && ac.right_local.length_squared() > TINY_SQ,
            "eject_flight.air_control.right_local",
            "bad_axis",
            "right_local must be finite and nonzero",
        )?;

        let lr = &self.landing;
        check(
            lr.max_landing_vy.is_finite(),
            "eject_flight.landing.max_landing_vy",
            "bad_landing",
            "max_landing_vy must be finite",
        )?;
        check(
            lr.ground_snap_gap.is_finite() && lr.ground_snap_gap >= 0.0,
            "eject_flight.landing.ground_snap_gap",
            "bad_landing",
            "ground_snap_gap must be finite and >= 0",
        )?;
        check(
            lr.min_normal_y.is_finite() && (0.0..=1.0).contains(&lr.min_normal_y),
            "eject_flight.landing.min_normal_y",
            "bad_landing",
            "min_normal_y must be finite and in [0, 1]",
        )?;
        match lr.fall_damage {
            FallDamageRule::None | FallDamageRule::Hook(_) => {}
            FallDamageRule::Linear {
                safe_speed,
                damage_per_mps,
            } => {
                check(
                    safe_speed.is_finite() && safe_speed >= 0.0,
                    "eject_flight.landing.fall_damage.safe_speed",
                    "bad_fall_damage",
                    "safe_speed must be finite and >= 0",
                )?;
                check(
                    damage_per_mps.is_finite() && damage_per_mps >= 0.0,
                    "eject_flight.landing.fall_damage.damage_per_mps",
                    "bad_fall_damage",
                    "damage_per_mps must be finite and >= 0",
                )?;
            }
            FallDamageRule::Quadratic {
                safe_speed,
                min_effective_speed,
                scale,
                round_floor: _,
                post_multiplier,
            } => {
                check(
                    safe_speed.is_finite() && safe_speed >= 0.0,
                    "eject_flight.landing.fall_damage.safe_speed",
                    "bad_fall_damage",
                    "safe_speed must be finite and >= 0",
                )?;
                check(
                    min_effective_speed.is_finite() && min_effective_speed >= 0.0,
                    "eject_flight.landing.fall_damage.min_effective_speed",
                    "bad_fall_damage",
                    "min_effective_speed must be finite and >= 0",
                )?;
                check(
                    scale.is_finite() && scale >= 0.0,
                    "eject_flight.landing.fall_damage.scale",
                    "bad_fall_damage",
                    "scale must be finite and >= 0",
                )?;
                check(
                    post_multiplier.is_finite() && post_multiplier >= 0.0,
                    "eject_flight.landing.fall_damage.post_multiplier",
                    "bad_fall_damage",
                    "post_multiplier must be finite and >= 0",
                )?;
            }
        }
        if let LandingStopRule::DampHorizontal { factor } = lr.stop_rule {
            check(
                factor.is_finite() && (0.0..=1.0).contains(&factor),
                "eject_flight.landing.stop_rule.factor",
                "bad_landing",
                "factor must be finite and in [0, 1]",
            )?;
        }
        Ok(())
    }
}

impl StateHash for EjectFlightParams {
    fn hash_into(&self, mix: &mut Mix) {
        self.gravity.hash_into(mix);
        self.drag.hash_into(mix);
        self.air_control.hash_into(mix);
        self.constrain_roof.hash_into(mix);
        self.landing.hash_into(mix);
    }
}

/// Summary recorded on the tick an ejected occupant lands.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LandingInfo {
    /// Measured impact speed in m/s (`>= 0`).
    pub impact_speed: f32,
    /// Fall damage reported by [`FallDamageRule`] (`>= 0`).
    pub damage: f32,
    /// Floor elevation at touchdown, meters.
    pub floor_height: f32,
    /// Floor normal at touchdown.
    pub floor_normal: Vec3,
    /// Kind of floor surface landed on.
    pub floor_kind: FloorKind,
    /// Total airborne ticks before touchdown.
    pub airborne_ticks: u32,
}

impl StateHash for LandingInfo {
    fn hash_into(&self, mix: &mut Mix) {
        self.impact_speed.hash_into(mix);
        self.damage.hash_into(mix);
        self.floor_height.hash_into(mix);
        self.floor_normal.hash_into(mix);
        self.floor_kind.hash_into(mix);
        mix.u64(u64::from(self.airborne_ticks));
    }
}

/// Flight lifecycle of an ejected occupant.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum EjecteePhase {
    /// Currently flying through the air.
    #[default]
    Airborne,
    /// Touchdown completed with the recorded [`LandingInfo`].
    Landed(LandingInfo),
}

impl StateHash for EjecteePhase {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Airborne => mix.u64(0),
            Self::Landed(info) => {
                mix.u64(1);
                info.hash_into(mix);
            }
        }
    }
}

/// Persistent deterministic state of one ejected occupant.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EjectedBody {
    /// Ejected occupant id.
    pub occupant: OccupantId,
    /// Carrier id the occupant ejected from.
    pub carrier_id: CarrierId,
    /// Seat index vacated on the carrier.
    pub seat_index: u16,
    /// Current world position, meters.
    pub position: Vec3,
    /// Current world linear velocity, m/s.
    pub velocity: Vec3,
    /// Current world orientation quaternion.
    pub rotation: Quaternion,
    /// Whole ticks spent airborne since ejection.
    pub airborne_ticks: u32,
    /// Highest world Y coordinate reached during the arc, meters.
    pub peak_y: f32,
    /// Airborne or landed state.
    pub phase: EjecteePhase,
}

impl EjectedBody {
    /// Whether the ejectee has landed on solid ground.
    #[must_use]
    pub const fn is_landed(&self) -> bool {
        matches!(self.phase, EjecteePhase::Landed(_))
    }

    /// Touchdown summary once landed.
    #[must_use]
    pub const fn landing(&self) -> Option<LandingInfo> {
        match self.phase {
            EjecteePhase::Airborne => None,
            EjecteePhase::Landed(info) => Some(info),
        }
    }
}

impl StateHash for EjectedBody {
    fn hash_into(&self, mix: &mut Mix) {
        self.occupant.hash_into(mix);
        self.carrier_id.hash_into(mix);
        mix.u64(u64::from(self.seat_index));
        self.position.hash_into(mix);
        self.velocity.hash_into(mix);
        self.rotation.hash_into(mix);
        mix.u64(u64::from(self.airborne_ticks));
        self.peak_y.hash_into(mix);
        self.phase.hash_into(mix);
    }
}

/// Per-tick steering input for an airborne ejectee.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EjectInput {
    /// Forward/backward wish axis in `[-1, 1]`.
    pub wish_forward: f32,
    /// Right/left wish axis in `[-1, 1]`.
    pub wish_right: f32,
    /// Optional explicit world yaw override in radians (`None` derives heading from `body.rotation`).
    pub heading_yaw: Option<f32>,
}

/// Outcome of one [`step_ejectee`] tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct EjectStepReport {
    /// True only on the exact tick the body transitioned from `Airborne` to `Landed`.
    pub landed_this_tick: bool,
    /// True if `constrain_roof` modified the position or velocity on this tick.
    pub hit_roof: bool,
    /// True if the body touched and slid off a steep slope this tick.
    pub slid_steep_slope: bool,
    /// Touchdown summary if landed on this tick (or already landed).
    pub landing: Option<LandingInfo>,
}

/// World queries required by seat exits and airborne ejectee landing.
///
/// Every method must be deterministic and free of nondeterministic state mutation.
pub trait SeatWorld {
    /// Sample the supporting floor below `(x, y, z)`, or `None` over a void.
    fn sample_floor(&self, x: f32, y: f32, z: f32) -> Option<FloorSample>;

    /// Constrain a rising or moving eject/exit segment `from -> pos` against overhead roofs,
    /// clamping `pos` and removing upward/into-roof components of `vel`.
    fn constrain_roof(&self, from: Vec3, pos: &mut Vec3, vel: &mut Vec3) {
        let _ = (from, pos, vel);
    }

    /// Whether a controlled exit from `carrier_pos` to `exit_pos` has clearance for
    /// `occupant_radius` (used by [`super::ExitPlacement::CandidateOffsets`]).
    fn is_exit_clear(&self, carrier_pos: Vec3, exit_pos: Vec3, occupant_radius: f32) -> bool {
        let _ = (carrier_pos, exit_pos, occupant_radius);
        true
    }
}

/// Simple deterministic flat ground with an optional flat ceiling height.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlatFloorWorld {
    /// Constant world floor height, meters.
    pub floor_y: f32,
    /// Optional constant roof height, meters (`None` = open sky).
    pub ceiling_y: Option<f32>,
    /// Floor surface normal (default `(0, 1, 0)`).
    pub floor_normal: [f32; 3],
}

impl Default for FlatFloorWorld {
    fn default() -> Self {
        Self {
            floor_y: 0.0,
            ceiling_y: None,
            floor_normal: [0.0, 1.0, 0.0],
        }
    }
}

impl FlatFloorWorld {
    /// Flat floor at `floor_y` with open sky and vertical normal `(0, 1, 0)`.
    #[must_use]
    pub const fn at(floor_y: f32) -> Self {
        Self {
            floor_y,
            ceiling_y: None,
            floor_normal: [0.0, 1.0, 0.0],
        }
    }

    /// Flat floor at `floor_y` under a flat ceiling at `ceiling_y`.
    #[must_use]
    pub const fn with_ceiling(floor_y: f32, ceiling_y: f32) -> Self {
        Self {
            floor_y,
            ceiling_y: Some(ceiling_y),
            floor_normal: [0.0, 1.0, 0.0],
        }
    }
}

impl SeatWorld for FlatFloorWorld {
    fn sample_floor(&self, _x: f32, _y: f32, _z: f32) -> Option<FloorSample> {
        Some(FloorSample {
            y: self.floor_y,
            normal: self.floor_normal,
            kind: FloorKind::Terrain,
            layer: 0,
            hit_id: FloorHitId::Terrain,
            rule: FloorRule::TerrainOnly,
        })
    }

    fn constrain_roof(&self, from: Vec3, pos: &mut Vec3, vel: &mut Vec3) {
        if let Some(cy) = self.ceiling_y
            && from.y <= cy
            && pos.y > cy
        {
            pos.y = cy;
            vel.y = det_min(vel.y, 0.0);
        }
    }
}

/// Adapter bridging any [`FloorQuery`] (such as `LayeredGround`) and an optional [`StaticTriSet`]
/// roof sweep (`mesh_push::sweep_roofs`) to [`SeatWorld`].
pub struct FloorQueryWorld<'a, F: FloorQuery + ?Sized> {
    /// Multi-level floor query.
    pub floor: &'a F,
    /// Layered or raw-grid lookup rule.
    pub ground_rule: GroundRule,
    /// Optional static triangle mesh for exact roof sweeps. When `None`, falls back to
    /// [`FloorQuery::ceiling_over`].
    pub roofs: Option<&'a StaticTriSet>,
    /// Vertical clearance reserved below ceilings returned by `ceiling_over`, meters (`>= 0`).
    pub head_clearance: f32,
    scratch: RefCell<Vec<u32>>,
}

impl<'a, F: FloorQuery + ?Sized> FloorQueryWorld<'a, F> {
    /// Wrap a [`FloorQuery`] with [`GroundRule::Layered`] and optional static roof geometry.
    #[must_use]
    pub fn new(floor: &'a F, roofs: Option<&'a StaticTriSet>) -> Self {
        Self {
            floor,
            ground_rule: GroundRule::Layered,
            roofs,
            head_clearance: 0.0,
            scratch: RefCell::new(Vec::new()),
        }
    }
}

impl<F: FloorQuery + ?Sized> SeatWorld for FloorQueryWorld<'_, F> {
    fn sample_floor(&self, x: f32, y: f32, z: f32) -> Option<FloorSample> {
        self.floor.floor_with_rule([x, z], y, self.ground_rule)
    }

    fn constrain_roof(&self, from: Vec3, pos: &mut Vec3, vel: &mut Vec3) {
        if let Some(set) = self.roofs {
            let mut scratch = self.scratch.borrow_mut();
            sweep_roofs(set, from, pos, vel, &mut scratch);
        } else if let Some(ceil_y) = self.floor.ceiling_over([pos.x, pos.z], from.y) {
            let limit = ceil_y - self.head_clearance;
            if from.y <= limit && pos.y > limit {
                pos.y = limit;
                vel.y = det_min(vel.y, 0.0);
            }
        }
    }
}

/// Deterministic game hooks for [`DragRule::Hook`] and [`FallDamageRule::Hook`].
pub trait EjectHooks {
    /// Post-drag velocity for [`DragRule::Hook`]. Default leaves `vel` unchanged.
    fn eject_drag(&mut self, hook: HookId, body: &EjectedBody, vel: Vec3, dt: f32) -> Vec3 {
        let _ = (hook, body, dt);
        vel
    }

    /// Touchdown damage for [`FallDamageRule::Hook`]. Default returns `0.0`.
    fn fall_damage(
        &mut self,
        hook: HookId,
        body: &EjectedBody,
        impact_speed: f32,
        floor: &FloorSample,
    ) -> f32 {
        let _ = (hook, body, impact_speed, floor);
        0.0
    }
}

/// Default empty hook implementation for [`EjectHooks`].
#[derive(Clone, Copy, Debug, Default)]
pub struct NoEjectHooks;

impl EjectHooks for NoEjectHooks {}

pub(crate) fn normalize_or<M: DetMath + ?Sized>(math: &M, v: Vec3, fallback: Vec3) -> Vec3 {
    let len_sq = (v.x * v.x + v.y * v.y) + v.z * v.z;
    if len_sq <= TINY_SQ {
        return fallback;
    }
    let inv = 1.0 / DetMath::sqrt(math, len_sq);
    Vec3::new(v.x * inv, v.y * inv, v.z * inv)
}

/// Build an upright (`+Y` up) quaternion whose `-Z` forward axis matches the horizontal
/// projection of `world_forward`, or `Quaternion::IDENTITY` if `world_forward` is nearly vertical.
#[must_use]
pub fn upright_from_forward<M: DetMath + ?Sized>(math: &M, world_forward: Vec3) -> Quaternion {
    let h_sq = world_forward.x * world_forward.x + world_forward.z * world_forward.z;
    if h_sq <= TINY_SQ {
        return Quaternion::IDENTITY;
    }
    let yaw = DetMath::atan2(math, -world_forward.x, -world_forward.z);
    axis_quat(math, Vec3::Y, yaw)
}

/// Advance one [`EjectedBody`] by `dt` seconds in exact scalar `f32` order.
///
/// # Errors
///
/// Refuses non-finite inputs (`dt <= 0` or non-finite, non-finite body or input, non-finite hook
/// output, or arithmetic overflow) without mutating `body`.
pub fn step_ejectee<M, W, H>(
    params: &EjectFlightParams,
    math: &M,
    world: &W,
    hooks: &mut H,
    body: &mut EjectedBody,
    input: &EjectInput,
    dt: f32,
) -> Result<EjectStepReport, SeatError>
where
    M: DetMath + ?Sized,
    W: SeatWorld + ?Sized,
    H: EjectHooks + ?Sized,
{
    check(
        dt.is_finite() && dt > 0.0,
        "dt",
        "bad_dt",
        "dt must be finite and > 0",
    )?;
    check(
        finite_vec(body.position)
            && finite_vec(body.velocity)
            && finite_quat(body.rotation)
            && body.peak_y.is_finite(),
        "ejectee",
        "bad_state",
        "ejectee position, velocity, rotation and peak_y must be finite",
    )?;
    check(
        input.wish_forward.is_finite()
            && input.wish_right.is_finite()
            && input.heading_yaw.is_none_or(f32::is_finite),
        "eject_input",
        "bad_input",
        "eject input fields must be finite",
    )?;

    if let EjecteePhase::Landed(info) = body.phase {
        return Ok(EjectStepReport {
            landed_this_tick: false,
            hit_roof: false,
            slid_steep_slope: false,
            landing: Some(info),
        });
    }

    let prev = body.position;
    let mut vel = Vec3::new(
        body.velocity.x + params.gravity.x * dt,
        body.velocity.y + params.gravity.y * dt,
        body.velocity.z + params.gravity.z * dt,
    );

    match params.drag {
        DragRule::None => {}
        DragRule::QuadraticTerminalY {
            terminal_speed,
            gravity_mag,
        } => {
            if vel.y < 0.0 {
                let ratio = (-vel.y) / terminal_speed;
                let drag_accel = gravity_mag * (ratio * ratio);
                vel.y = det_min(vel.y + drag_accel * dt, 0.0);
            }
        }
        DragRule::Linear { coefficient } => {
            let factor = det_clamp(1.0 - coefficient * dt, 0.0, 1.0);
            vel = vel.scale(factor);
        }
        DragRule::Hook(h) => {
            vel = hooks.eject_drag(h, body, vel, dt);
            check(
                finite_vec(vel),
                "hooks.eject_drag",
                "bad_hook_output",
                "eject_drag hook returned a non-finite velocity",
            )?;
        }
    }

    let ac = &params.air_control;
    if ac.enabled && vel.y <= ac.max_control_rise_speed {
        let wf = det_clamp(input.wish_forward, -1.0, 1.0);
        let wr = det_clamp(input.wish_right, -1.0, 1.0);
        if wf != 0.0 || wr != 0.0 {
            let basis_q = match input.heading_yaw {
                Some(yaw) => axis_quat(math, Vec3::Y, yaw),
                None => body.rotation,
            };
            let raw_fwd = basis_q.rotate(ac.forward_local);
            let fwd_h = normalize_or(math, Vec3::new(raw_fwd.x, 0.0, raw_fwd.z), DEFAULT_FORWARD_LOCAL);
            let raw_right = basis_q.rotate(ac.right_local);
            let right_h = normalize_or(
                math,
                Vec3::new(raw_right.x, 0.0, raw_right.z),
                DEFAULT_RIGHT_LOCAL,
            );
            let target_vx = fwd_h.x * (wf * ac.forward_speed) + right_h.x * (wr * ac.side_speed);
            let target_vz = fwd_h.z * (wf * ac.forward_speed) + right_h.z * (wr * ac.side_speed);
            let dvx = target_vx - vel.x;
            let dvz = target_vz - vel.z;
            match ac.mode {
                AirControlMode::AccelCapped => {
                    let max_dv = ac.air_accel * dt;
                    let dist_sq = dvx * dvx + dvz * dvz;
                    if dist_sq > max_dv * max_dv && dist_sq > TINY_SQ {
                        let scale = max_dv / DetMath::sqrt(math, dist_sq);
                        vel.x += dvx * scale;
                        vel.z += dvz * scale;
                    } else {
                        vel.x = target_vx;
                        vel.z = target_vz;
                    }
                }
                AirControlMode::LinearBlend => {
                    let factor = det_clamp(ac.air_accel * dt, 0.0, 1.0);
                    vel.x += dvx * factor;
                    vel.z += dvz * factor;
                }
            }
        }
    }

    let mut next_pos = Vec3::new(prev.x + vel.x * dt, prev.y + vel.y * dt, prev.z + vel.z * dt);

    let mut hit_roof = false;
    if params.constrain_roof {
        let pre_p = next_pos;
        let pre_v = vel;
        world.constrain_roof(prev, &mut next_pos, &mut vel);
        hit_roof = next_pos.x.to_bits() != pre_p.x.to_bits()
            || next_pos.y.to_bits() != pre_p.y.to_bits()
            || next_pos.z.to_bits() != pre_p.z.to_bits()
            || vel.x.to_bits() != pre_v.x.to_bits()
            || vel.y.to_bits() != pre_v.y.to_bits()
            || vel.z.to_bits() != pre_v.z.to_bits();
    }

    let next_peak = det_max(body.peak_y, next_pos.y);
    let next_ticks = body.airborne_ticks.saturating_add(1);
    let mut next_phase = EjecteePhase::Airborne;
    let mut landed_this_tick = false;
    let mut slid_steep_slope = false;

    let query_y = det_max(prev.y, next_pos.y);
    if let Some(floor) = world.sample_floor(next_pos.x, query_y, next_pos.z) {
        check(
            floor.y.is_finite()
                && floor.normal[0].is_finite()
                && floor.normal[1].is_finite()
                && floor.normal[2].is_finite(),
            "world.sample_floor",
            "bad_floor",
            "floor sample must be finite",
        )?;
        let lr = &params.landing;
        let touches_floor = next_ticks >= lr.min_airborne_ticks
            && vel.y <= lr.max_landing_vy
            && next_pos.y <= floor.y + lr.ground_snap_gap;
        if touches_floor {
            let floor_n = normalize_or(
                math,
                Vec3::new(floor.normal[0], floor.normal[1], floor.normal[2]),
                Vec3::Y,
            );
            if floor_n.y < lr.min_normal_y && lr.steep_rule == SteepLandingRule::Slide {
                slid_steep_slope = true;
                next_pos.y = det_max(next_pos.y, floor.y);
                let into = vel.dot(floor_n);
                if into < 0.0 {
                    vel = Vec3::new(
                        vel.x - floor_n.x * into,
                        vel.y - floor_n.y * into,
                        vel.z - floor_n.z * into,
                    );
                }
            } else {
                let impact_speed = match lr.impact_speed_rule {
                    ImpactSpeedRule::DownwardY => det_max(-vel.y, 0.0),
                    ImpactSpeedRule::AlongNormal => det_max(-vel.dot(floor_n), 0.0),
                    ImpactSpeedRule::TotalSpeed => DetMath::sqrt(math, vel.length_squared()),
                };
                let damage = compute_fall_damage(lr.fall_damage, hooks, body, impact_speed, &floor)?;
                next_pos.y = floor.y;
                match lr.stop_rule {
                    LandingStopRule::StopVertical => {
                        vel.y = 0.0;
                    }
                    LandingStopRule::StopAll => {
                        vel = Vec3::ZERO;
                    }
                    LandingStopRule::DampHorizontal { factor } => {
                        vel = Vec3::new(vel.x * factor, 0.0, vel.z * factor);
                    }
                }
                next_phase = EjecteePhase::Landed(LandingInfo {
                    impact_speed,
                    damage,
                    floor_height: floor.y,
                    floor_normal: floor_n,
                    floor_kind: floor.kind,
                    airborne_ticks: next_ticks,
                });
                landed_this_tick = true;
            }
        }
    }

    check(
        finite_vec(next_pos) && finite_vec(vel) && next_peak.is_finite(),
        "ejectee",
        "overflow",
        "ejectee step produced non-finite state",
    )?;

    body.position = next_pos;
    body.velocity = vel;
    body.peak_y = next_peak;
    body.airborne_ticks = next_ticks;
    body.phase = next_phase;

    Ok(EjectStepReport {
        landed_this_tick,
        hit_roof,
        slid_steep_slope,
        landing: body.landing(),
    })
}

fn compute_fall_damage<H: EjectHooks + ?Sized>(
    rule: FallDamageRule,
    hooks: &mut H,
    body: &EjectedBody,
    impact_speed: f32,
    floor: &FloorSample,
) -> Result<f32, SeatError> {
    let damage = match rule {
        FallDamageRule::None => 0.0,
        FallDamageRule::Linear {
            safe_speed,
            damage_per_mps,
        } => det_max(impact_speed - safe_speed, 0.0) * damage_per_mps,
        FallDamageRule::Quadratic {
            safe_speed,
            min_effective_speed,
            scale,
            round_floor,
            post_multiplier,
        } => {
            let eff = det_max(impact_speed - safe_speed, 0.0);
            if eff <= min_effective_speed {
                0.0
            } else {
                let raw = (eff * eff) * scale;
                let base = if round_floor { raw.floor() } else { raw };
                base * post_multiplier
            }
        }
        FallDamageRule::Hook(h) => {
            let d = hooks.fall_damage(h, body, impact_speed, floor);
            check(
                d.is_finite() && d >= 0.0,
                "hooks.fall_damage",
                "bad_hook_output",
                "fall_damage hook must return finite damage >= 0",
            )?;
            d
        }
    };
    check(
        damage.is_finite() && damage >= 0.0,
        "eject_flight.landing.fall_damage",
        "overflow",
        "fall damage computation overflowed",
    )?;
    Ok(damage)
}
