// SPDX-License-Identifier: MPL-2.0
//! Typed core dispatch for the deterministic hover law, without converting saved state.
//!
//! The existing step owns velocity, attitude and height above ground. Position remains the host's
//! responsibility. Floor lookup uses the shared query at the supplied world position; no floor
//! reads as a non-finite sample, invoking the existing previous-floor fallback.

use super::{ClimbTuning, HoverLimits, HoverParams, HoverState, StepReport, WorldPhysics};
use regia_phys_core::Mode;
use regia_phys_core::hover::{HoverError, HoverGround, HoverIntegrator, HoverRules};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::floor::GroundRule;

/// Complete per-tick settings for [`regia_phys_core::hover::step_hover`] with
/// [`HoverRules::DetsimLaw`]. Values are passed directly to [`super::step_with`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoreHoverParams {
    /// Floating-point environment and execution mode.
    pub mode: Mode,
    /// Existing per-hull settings.
    pub hull: HoverParams,
    /// Existing model limit settings.
    pub limits: HoverLimits,
    /// Existing climb and flight rules.
    pub climb: ClimbTuning,
    /// Existing gravity and air settings.
    pub world: WorldPhysics,
    /// Fixed step duration in seconds; invalid values retain the existing no-op behavior.
    pub dt: f32,
    /// World position at which the shared floor query is made; not integrated by this law.
    pub position: Vec3,
    /// Whether floor lookup includes layered floors or reads raw terrain.
    pub ground_rule: GroundRule,
}

impl Default for CoreHoverParams {
    fn default() -> Self {
        Self {
            mode: Mode::Strict,
            hull: HoverParams::default(),
            limits: HoverLimits::DEFAULT,
            climb: ClimbTuning::default(),
            world: super::DEFAULT_WORLD,
            dt: crate::tick::tick_dt(),
            position: Vec3::ZERO,
            ground_rule: GroundRule::Layered,
        }
    }
}

impl HoverIntegrator for HoverState {
    type Input = [f32; 3];
    type Params = CoreHoverParams;
    type Report = StepReport;
    const LAW: HoverRules = HoverRules::DetsimLaw;

    fn mode(params: &Self::Params) -> Mode {
        params.mode
    }

    fn integrate<G: HoverGround + ?Sized>(
        &mut self,
        input: &Self::Input,
        ground: &G,
        params: &Self::Params,
    ) -> Result<Self::Report, HoverError> {
        let p = params.position;
        let height = ground
            .floor_with_rule([p.x, p.z], p.y, params.ground_rule)
            .map_or(f32::NAN, |floor| floor.y);
        Ok(super::step_with(
            &params.hull,
            &params.limits,
            &params.climb,
            &params.world,
            self,
            input,
            height,
            params.dt,
        ))
    }
}

use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::state::{DetReader, DetState, DetStateError, DetWriter};

impl StateHash for HoverState {
    fn hash_into(&self, mix: &mut Mix) {
        self.velocity.hash_into(mix);
        self.vertical_vel.hash_into(mix);
        self.yaw.hash_into(mix);
        self.yaw_rate.hash_into(mix);
        self.airborne.hash_into(mix);
        self.jump_active.hash_into(mix);
        self.altitude.hash_into(mix);
        self.prev_terrain.hash_into(mix);
        self.hop_cooldown.hash_into(mix);
        self.ground_climb.hash_into(mix);
        self.slope.hash_into(mix);
        self.roll.hash_into(mix);
        self.roll_rate.hash_into(mix);
        self.pitch.hash_into(mix);
        self.level_off.hash_into(mix);
        self.yaw_modern.hash_into(mix);
        self.coast_drop_left.hash_into(mix);
        self.thrusting.hash_into(mix);
        self.ground_pitch.hash_into(mix);
        self.ground_roll.hash_into(mix);
        self.cushion_pitch.hash_into(mix);
        self.cushion_pitch_rate.hash_into(mix);
    }
}
impl DetState for HoverState {
    const STATE_TAG: [u8; 8] = *b"dethover";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        for v in self.velocity {
            w.f32(v);
        }
        w.f32(self.vertical_vel);
        w.f32(self.yaw);
        w.f32(self.yaw_rate);
        w.bool(self.airborne);
        w.bool(self.jump_active);
        w.f32(self.altitude);
        w.bool(self.prev_terrain.is_some());
        if let Some(v) = self.prev_terrain {
            w.f32(v);
        }
        w.f32(self.hop_cooldown);
        w.f32(self.ground_climb);
        w.f32(self.slope);
        w.f32(self.roll);
        w.f32(self.roll_rate);
        w.f32(self.pitch);
        w.bool(self.level_off);
        w.bool(self.yaw_modern);
        w.f32(self.coast_drop_left);
        w.bool(self.thrusting);
        w.f32(self.ground_pitch);
        w.f32(self.ground_roll);
        w.f32(self.cushion_pitch);
        w.f32(self.cushion_pitch_rate);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            velocity: [r.f32()?, r.f32()?, r.f32()?],
            vertical_vel: r.f32()?,
            yaw: r.f32()?,
            yaw_rate: r.f32()?,
            airborne: r.bool()?,
            jump_active: r.bool()?,
            altitude: r.f32()?,
            prev_terrain: if r.bool()? { Some(r.f32()?) } else { None },
            hop_cooldown: r.f32()?,
            ground_climb: r.f32()?,
            slope: r.f32()?,
            roll: r.f32()?,
            roll_rate: r.f32()?,
            pitch: r.f32()?,
            level_off: r.bool()?,
            yaw_modern: r.bool()?,
            coast_drop_left: r.f32()?,
            thrusting: r.bool()?,
            ground_pitch: r.f32()?,
            ground_roll: r.f32()?,
            cushion_pitch: r.f32()?,
            cushion_pitch_rate: r.f32()?,
        })
    }
}

pub(super) fn save_hull(p: &HoverParams, w: &mut DetWriter) {
    w.f32(p.ride_height);
    w.f32(p.coast_drag);
    w.f32(p.thrust_drag);
    w.f32(p.height_spring);
    w.f32(p.height_damper);
    w.f32(p.lean_pitch_per_throttle);
    w.f32(p.lean_pitch_per_speed);
    w.f32(p.lean_roll_per_strafe);
    w.f32(p.lean_roll_per_yaw_rate);
    w.f32(p.max_forward_speed);
    w.f32(p.max_reverse_speed);
    w.f32(p.max_strafe_speed);
    w.f32(p.thrust_accel);
    w.f32(p.brake_accel);
    w.f32(p.yaw_rate_at_rest);
    w.f32(p.yaw_rate_at_speed);
    w.f32(p.yaw_response);
    w.f32(p.jump_speed);
    w.f32(p.lateral_drag);
    w.f32(p.thrust_taper);
    w.f32(p.yaw_release_response);
    w.f32(p.yaw_response_at_speed);
    w.f32(p.yaw_deadband);
    w.f32(p.roll_slip);
    w.f32(p.hover_lead);
    w.f32(p.slope_pull);
    w.f32(p.accel_drag_high);
    w.f32(p.drag_knee);
    w.f32(p.turbo_scale);
    w.f32(p.lat_grip);
    w.f32(p.turn_bleed);
    w.f32(p.strafe_thrust_share);
    w.f32(p.reverse_thrust_share);
    w.f32(p.coast_drop);
    w.f32(p.coast_drop_share);
    w.f32(p.roll_bank);
    w.f32(p.coast_drop_tau);
    w.f32(p.roll_spring_omega);
    w.f32(p.roll_spring_zeta);
    w.f32(p.cushion_compress_damp_share);
    w.f32(p.cushion_terrain_share);
    w.f32(p.cushion_pitch_omega);
    w.f32(p.cushion_pitch_zeta);
    w.f32(p.cushion_reach_full_m);
    w.f32(p.cushion_reach_band_m);
}
pub(super) fn load_hull(r: &mut DetReader<'_>) -> Result<HoverParams, DetStateError> {
    Ok(HoverParams {
        ride_height: r.f32()?,
        coast_drag: r.f32()?,
        thrust_drag: r.f32()?,
        height_spring: r.f32()?,
        height_damper: r.f32()?,
        lean_pitch_per_throttle: r.f32()?,
        lean_pitch_per_speed: r.f32()?,
        lean_roll_per_strafe: r.f32()?,
        lean_roll_per_yaw_rate: r.f32()?,
        max_forward_speed: r.f32()?,
        max_reverse_speed: r.f32()?,
        max_strafe_speed: r.f32()?,
        thrust_accel: r.f32()?,
        brake_accel: r.f32()?,
        yaw_rate_at_rest: r.f32()?,
        yaw_rate_at_speed: r.f32()?,
        yaw_response: r.f32()?,
        jump_speed: r.f32()?,
        lateral_drag: r.f32()?,
        thrust_taper: r.f32()?,
        yaw_release_response: r.f32()?,
        yaw_response_at_speed: r.f32()?,
        yaw_deadband: r.f32()?,
        roll_slip: r.f32()?,
        hover_lead: r.f32()?,
        slope_pull: r.f32()?,
        accel_drag_high: r.f32()?,
        drag_knee: r.f32()?,
        turbo_scale: r.f32()?,
        lat_grip: r.f32()?,
        turn_bleed: r.f32()?,
        strafe_thrust_share: r.f32()?,
        reverse_thrust_share: r.f32()?,
        coast_drop: r.f32()?,
        coast_drop_share: r.f32()?,
        roll_bank: r.f32()?,
        coast_drop_tau: r.f32()?,
        roll_spring_omega: r.f32()?,
        roll_spring_zeta: r.f32()?,
        cushion_compress_damp_share: r.f32()?,
        cushion_terrain_share: r.f32()?,
        cushion_pitch_omega: r.f32()?,
        cushion_pitch_zeta: r.f32()?,
        cushion_reach_full_m: r.f32()?,
        cushion_reach_band_m: r.f32()?,
    })
}
pub(super) fn hash_hull(p: &HoverParams, m: &mut Mix) {
    p.ride_height.hash_into(m);
    p.coast_drag.hash_into(m);
    p.thrust_drag.hash_into(m);
    p.height_spring.hash_into(m);
    p.height_damper.hash_into(m);
    p.lean_pitch_per_throttle.hash_into(m);
    p.lean_pitch_per_speed.hash_into(m);
    p.lean_roll_per_strafe.hash_into(m);
    p.lean_roll_per_yaw_rate.hash_into(m);
    p.max_forward_speed.hash_into(m);
    p.max_reverse_speed.hash_into(m);
    p.max_strafe_speed.hash_into(m);
    p.thrust_accel.hash_into(m);
    p.brake_accel.hash_into(m);
    p.yaw_rate_at_rest.hash_into(m);
    p.yaw_rate_at_speed.hash_into(m);
    p.yaw_response.hash_into(m);
    p.jump_speed.hash_into(m);
    p.lateral_drag.hash_into(m);
    p.thrust_taper.hash_into(m);
    p.yaw_release_response.hash_into(m);
    p.yaw_response_at_speed.hash_into(m);
    p.yaw_deadband.hash_into(m);
    p.roll_slip.hash_into(m);
    p.hover_lead.hash_into(m);
    p.slope_pull.hash_into(m);
    p.accel_drag_high.hash_into(m);
    p.drag_knee.hash_into(m);
    p.turbo_scale.hash_into(m);
    p.lat_grip.hash_into(m);
    p.turn_bleed.hash_into(m);
    p.strafe_thrust_share.hash_into(m);
    p.reverse_thrust_share.hash_into(m);
    p.coast_drop.hash_into(m);
    p.coast_drop_share.hash_into(m);
    p.roll_bank.hash_into(m);
    p.coast_drop_tau.hash_into(m);
    p.roll_spring_omega.hash_into(m);
    p.roll_spring_zeta.hash_into(m);
    p.cushion_compress_damp_share.hash_into(m);
    p.cushion_terrain_share.hash_into(m);
    p.cushion_pitch_omega.hash_into(m);
    p.cushion_pitch_zeta.hash_into(m);
    p.cushion_reach_full_m.hash_into(m);
    p.cushion_reach_band_m.hash_into(m);
}

fn save_limits(p: &HoverLimits, w: &mut DetWriter) {
    w.f32(p.hop_apex_m);
    w.f32(p.hop_cooldown_s);
    w.f32(p.hop_land_keep);
    w.f32(p.jump_feel_gravity_min);
    w.f32(p.aim_modern_yaw_alpha);
    w.f32(p.lat_straighten_grip);
    w.f32(p.airborne_steer_authority);
    w.f32(p.airborne_eps_m);
    w.f32(p.drag_input_threshold);
    w.f32(p.crest_fall_min_m_s2);
    w.f32(p.crest_soft_band_m);
    w.f32(p.slope_sin_max);
    w.f32(p.hover_lead_smooth_s);
    w.f32(p.hover_cliff_slope);
    w.f32(p.grade_smooth_s);
    w.f32(p.grade_teleport_m);
    w.f32(p.overspeed_bleed);
    w.f32(p.air_attitude_m);
    w.f32(p.air_lift_max_g);
    w.f32(p.free_roll_rate_rad_s);
    w.f32(p.free_roll_track);
    w.f32(p.roll_lean_max);
    w.f32(p.cushion_pitch_max);
}
fn load_limits(r: &mut DetReader<'_>) -> Result<HoverLimits, DetStateError> {
    Ok(HoverLimits {
        hop_apex_m: r.f32()?,
        hop_cooldown_s: r.f32()?,
        hop_land_keep: r.f32()?,
        jump_feel_gravity_min: r.f32()?,
        aim_modern_yaw_alpha: r.f32()?,
        lat_straighten_grip: r.f32()?,
        airborne_steer_authority: r.f32()?,
        airborne_eps_m: r.f32()?,
        drag_input_threshold: r.f32()?,
        crest_fall_min_m_s2: r.f32()?,
        crest_soft_band_m: r.f32()?,
        slope_sin_max: r.f32()?,
        hover_lead_smooth_s: r.f32()?,
        hover_cliff_slope: r.f32()?,
        grade_smooth_s: r.f32()?,
        grade_teleport_m: r.f32()?,
        overspeed_bleed: r.f32()?,
        air_attitude_m: r.f32()?,
        air_lift_max_g: r.f32()?,
        free_roll_rate_rad_s: r.f32()?,
        free_roll_track: r.f32()?,
        roll_lean_max: r.f32()?,
        cushion_pitch_max: r.f32()?,
    })
}
fn hash_limits(p: &HoverLimits, m: &mut Mix) {
    p.hop_apex_m.hash_into(m);
    p.hop_cooldown_s.hash_into(m);
    p.hop_land_keep.hash_into(m);
    p.jump_feel_gravity_min.hash_into(m);
    p.aim_modern_yaw_alpha.hash_into(m);
    p.lat_straighten_grip.hash_into(m);
    p.airborne_steer_authority.hash_into(m);
    p.airborne_eps_m.hash_into(m);
    p.drag_input_threshold.hash_into(m);
    p.crest_fall_min_m_s2.hash_into(m);
    p.crest_soft_band_m.hash_into(m);
    p.slope_sin_max.hash_into(m);
    p.hover_lead_smooth_s.hash_into(m);
    p.hover_cliff_slope.hash_into(m);
    p.grade_smooth_s.hash_into(m);
    p.grade_teleport_m.hash_into(m);
    p.overspeed_bleed.hash_into(m);
    p.air_attitude_m.hash_into(m);
    p.air_lift_max_g.hash_into(m);
    p.free_roll_rate_rad_s.hash_into(m);
    p.free_roll_track.hash_into(m);
    p.roll_lean_max.hash_into(m);
    p.cushion_pitch_max.hash_into(m);
}

fn save_flight(p: &super::FlightRules, w: &mut DetWriter) {
    w.f32(p.ride_max_m);
    w.bool(p.cut_lift_on_crest);
    w.f32(p.crest_down_force);
    w.bool(p.hug_downhill);
    w.f32(p.lift_accel_max);
    w.bool(p.contact_keeps_lift);
    w.bool(p.fall_damped);
}
fn load_flight(r: &mut DetReader<'_>) -> Result<super::FlightRules, DetStateError> {
    Ok(super::FlightRules {
        ride_max_m: r.f32()?,
        cut_lift_on_crest: r.bool()?,
        crest_down_force: r.f32()?,
        hug_downhill: r.bool()?,
        lift_accel_max: r.f32()?,
        contact_keeps_lift: r.bool()?,
        fall_damped: r.bool()?,
    })
}
fn hash_flight(p: &super::FlightRules, m: &mut Mix) {
    p.ride_max_m.hash_into(m);
    p.cut_lift_on_crest.hash_into(m);
    p.crest_down_force.hash_into(m);
    p.hug_downhill.hash_into(m);
    p.lift_accel_max.hash_into(m);
    p.contact_keeps_lift.hash_into(m);
    p.fall_damped.hash_into(m);
}

fn save_climb(p: &ClimbTuning, w: &mut DetWriter) {
    w.f32(p.slope_free_deg);
    w.f32(p.slope_band_deg);
    w.f32(p.fan_free_m);
    w.f32(p.fan_band_m);
    w.f32(p.air_decel);
    w.f32(p.lead_climb_max);
    w.f32(p.lead_max_rise);
    save_flight(&p.flight, w);
}
fn load_climb(r: &mut DetReader<'_>) -> Result<ClimbTuning, DetStateError> {
    Ok(ClimbTuning {
        slope_free_deg: r.f32()?,
        slope_band_deg: r.f32()?,
        fan_free_m: r.f32()?,
        fan_band_m: r.f32()?,
        air_decel: r.f32()?,
        lead_climb_max: r.f32()?,
        lead_max_rise: r.f32()?,
        flight: load_flight(r)?,
    })
}
fn hash_climb(p: &ClimbTuning, m: &mut Mix) {
    p.slope_free_deg.hash_into(m);
    p.slope_band_deg.hash_into(m);
    p.fan_free_m.hash_into(m);
    p.fan_band_m.hash_into(m);
    p.air_decel.hash_into(m);
    p.lead_climb_max.hash_into(m);
    p.lead_max_rise.hash_into(m);
    hash_flight(&p.flight, m);
}

fn save_world(p: &WorldPhysics, w: &mut DetWriter) {
    w.f32(p.gravity_m_s2);
    w.f32(p.air_density_kg_m3);
    w.bool(p.vacuum);
    w.u8(match p.low_g {
        crate::ballistic::LowG::Governor => 0,
        crate::ballistic::LowG::Physical => 1,
    });
}
fn load_world(r: &mut DetReader<'_>) -> Result<WorldPhysics, DetStateError> {
    Ok(WorldPhysics {
        gravity_m_s2: r.f32()?,
        air_density_kg_m3: r.f32()?,
        vacuum: r.bool()?,
        low_g: match r.u8()? {
            0 => crate::ballistic::LowG::Governor,
            1 => crate::ballistic::LowG::Physical,
            _ => return Err(DetStateError::bad_value("hover low gravity rule")),
        },
    })
}
fn hash_world(p: &WorldPhysics, m: &mut Mix) {
    p.gravity_m_s2.hash_into(m);
    p.air_density_kg_m3.hash_into(m);
    p.vacuum.hash_into(m);
    let mode: u8 = match p.low_g {
        crate::ballistic::LowG::Governor => 0,
        crate::ballistic::LowG::Physical => 1,
    };
    mode.hash_into(m);
}

impl StateHash for CoreHoverParams {
    fn hash_into(&self, m: &mut Mix) {
        u8::from(self.mode == Mode::Fast).hash_into(m);
        hash_hull(&self.hull, m);
        hash_limits(&self.limits, m);
        hash_climb(&self.climb, m);
        hash_world(&self.world, m);
        self.dt.hash_into(m);
        self.position.to_array().hash_into(m);
        self.ground_rule.hash_into(m);
    }
}
impl DetState for CoreHoverParams {
    const STATE_TAG: [u8; 8] = *b"dhvparam";
    const STATE_VERSION: u32 = 1;
    fn save(&self, w: &mut DetWriter) {
        w.u8(u8::from(self.mode == Mode::Fast));
        save_hull(&self.hull, w);
        save_limits(&self.limits, w);
        save_climb(&self.climb, w);
        save_world(&self.world, w);
        w.f32(self.dt);
        for v in self.position.to_array() {
            w.f32(v);
        }
        self.ground_rule.save(w);
    }
    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let mode = match r.u8()? {
            0 => Mode::Strict,
            1 => Mode::Fast,
            _ => return Err(DetStateError::bad_value("hover mode")),
        };
        Ok(Self {
            mode,
            hull: load_hull(r)?,
            limits: load_limits(r)?,
            climb: load_climb(r)?,
            world: load_world(r)?,
            dt: r.f32()?,
            position: Vec3::new(r.f32()?, r.f32()?, r.f32()?),
            ground_rule: GroundRule::load(r)?,
        })
    }
}
