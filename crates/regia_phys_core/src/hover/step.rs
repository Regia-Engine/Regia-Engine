// SPDX-License-Identifier: MPL-2.0
//! Fixed-order axis-spring integration over floor queries.

use super::ground::GroundView;
use super::primitives::clamp_keep_bits;
use super::{
    AxisStep, HoverClass, HoverError, HoverGround, HoverInput, HoverIntegrator, HoverNonFinite, HoverParams,
    HoverPilot, HoverRules, HoverState, axis_speed, coast_friction, finite_velocity, ground_spring,
    jet_accel, quad_drag,
};
use crate::Mode;
use crate::float::{det_max, det_min};
use crate::linalg::{Vec3, sqrt};
use crate::motion::terrain_slide::terrain_wall_slide;
use crate::motion::{SlideBody, TerrainWallParams};
use crate::portable::{sin_cos_small, vec};
use crate::query::floor::SurfaceTag;
use crate::types::{Basis3, BasisPose};

/// Contact closing speeds, metres per second, before a host applies gameplay consequences.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GroundHit {
    /// Closing speed on entering spring range after a fall.
    pub fall: f32,
    /// Closing speed removed by a steep floor or terrain wall.
    pub terrain: f32,
}
impl GroundHit {
    /// Larger of the fall and terrain closing speeds.
    pub fn speed(self) -> f32 {
        det_max(self.fall, self.terrain)
    }
}
/// Non-fatal condition recovered by the controller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HoverDiagnostic {
    /// A non-finite motion component was replaced, or a poisoned pose was refused.
    NonFinite,
}
/// Result of an axis-spring tick.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HoverOutcome {
    /// Contact closing speeds for host collision and damage rules.
    pub hit: GroundHit,
    /// Whether any non-finite input state or computed motion required recovery.
    pub non_finite: bool,
    /// Host surface tag sampled at the start of the tick, before the position update.
    pub surface: SurfaceTag,
}
impl HoverOutcome {
    /// The returned diagnostic, without process-global logging or counters.
    pub fn diagnostic(self) -> Option<HoverDiagnostic> {
        self.non_finite.then_some(HoverDiagnostic::NonFinite)
    }
}

impl HoverIntegrator for HoverState {
    type Input = HoverInput;
    type Params = HoverParams;
    type Report = HoverOutcome;
    const LAW: HoverRules = HoverRules::AxisSpringLaw;
    fn mode(p: &HoverParams) -> Mode {
        p.mode
    }
    fn integrate<G: HoverGround + ?Sized>(
        &mut self,
        input: &HoverInput,
        g: &G,
        p: &HoverParams,
    ) -> Result<HoverOutcome, HoverError> {
        if !p.is_valid() || !self.params.valid(p.policy.class_range) {
            return Err(HoverError::BadParams);
        }
        let finite = |v: Vec3| v.to_array().iter().all(|x| x.is_finite());
        if !finite(self.pose.position) {
            return Ok(HoverOutcome {
                non_finite: true,
                ..HoverOutcome::default()
            });
        }
        let recover = p.policy.non_finite == HoverNonFinite::Recover;
        let surface = g.hover_surface(self.pose.position);
        let mut pose = self.pose;
        self.pilot = input.pilot();
        let ground = GroundView { ground: g };
        let mut non_finite = !finite(self.velocity)
            || !finite(pose.rotation.front)
            || !finite(pose.rotation.up)
            || !finite(pose.rotation.right)
            || ![
                self.yaw_rate,
                self.pitch,
                self.roll,
                self.pitch_rate,
                self.roll_rate,
            ]
            .iter()
            .all(|v| v.is_finite());
        for value in [
            &mut self.yaw_rate,
            &mut self.pitch,
            &mut self.roll,
            &mut self.pitch_rate,
            &mut self.roll_rate,
        ] {
            if !value.is_finite() {
                non_finite = true;
                if recover {
                    *value = 0.0;
                }
            }
        }
        let hit = integrate(&mut pose, self, Some(&ground), input, p, &mut non_finite);
        for value in [
            &mut self.yaw_rate,
            &mut self.pitch,
            &mut self.roll,
            &mut self.pitch_rate,
            &mut self.roll_rate,
        ] {
            if !value.is_finite() {
                non_finite = true;
                if recover {
                    *value = 0.0;
                }
            }
        }

        let pose_finite = finite(pose.position);
        non_finite |= !pose_finite;
        if pose_finite || !recover {
            self.pose = pose;
        } else {
            self.velocity = Vec3::ZERO;
        }
        Ok(HoverOutcome {
            hit,
            non_finite,
            surface,
        })
    }
}

trait OrderedF32 {
    fn hmin(self, other: f32) -> f32;
    fn hmax(self, other: f32) -> f32;
    fn hclamp(self, lo: f32, hi: f32) -> f32;
    fn hsqrt(self) -> f32;
}
impl OrderedF32 for f32 {
    fn hmin(self, other: f32) -> f32 {
        det_min(self, other)
    }
    fn hmax(self, other: f32) -> f32 {
        det_max(self, other)
    }
    fn hclamp(self, lo: f32, hi: f32) -> f32 {
        clamp_keep_bits(self, lo, hi)
    }
    fn hsqrt(self) -> f32 {
        sqrt(self)
    }
}
fn normalize_or(v: Vec3, fallback: Vec3) -> Vec3 {
    let a = vec::normalize_or(&crate::PinnedLibm, v.to_array(), fallback.to_array());
    Vec3::new(a[0], a[1], a[2])
}
fn cross(a: Vec3, b: Vec3) -> Vec3 {
    a.cross(b)
}
fn floor_normal(g: (f32, f32)) -> Vec3 {
    let n = crate::geom::height::normal([g.0, g.1]);
    Vec3::new(n[0], n[1], n[2])
}
/// Pull a body origin down to a tick-start ceiling and drop upward speed.
///
/// `None` and a non-finite limit return without writing, so an opted-out query keeps the
/// unclamped step. The same limit is applied after the vertical integrate and again after the
/// floor snap, which would otherwise be able to place the origin through the roof.
fn apply_ceiling(pos: &mut Vec3, v: &mut Vec3, limit: Option<f32>) {
    let Some(limit) = limit else {
        return;
    };
    // A NaN origin is not strictly above the ceiling, so it stays for the non-finite path.
    if !limit.is_finite() || !matches!(pos.y.partial_cmp(&limit), Some(std::cmp::Ordering::Greater)) {
        return;
    }
    pos.y = limit;
    if v.y > 0.0 {
        v.y = 0.0;
    }
}

fn clean_velocity(v: Vec3, non_finite: &mut bool) -> Vec3 {
    let (v, reset) = finite_velocity(v);
    *non_finite |= reset;
    v
}

fn integrate<G: HoverGround + ?Sized>(
    transform: &mut BasisPose,
    hover: &mut HoverState,
    ground: Option<&GroundView<'_, G>>,
    input: &HoverInput,
    tuning: &HoverParams,
    non_finite: &mut bool,
) -> GroundHit {
    let frozen = input.frozen;
    let player = input.player;
    let yaw_command = input.yaw_command.filter(|v| v.is_finite());
    let dt = tuning.dt();
    let player = player.unwrap_or(hover.pilot.manual);
    let p = tuning.params(hover.params);
    let mut pos = transform.position;
    if ![pos.x, pos.y, pos.z].iter().all(|c| c.is_finite()) {
        return GroundHit::default();
    }
    let pilot = if frozen {
        HoverPilot::default()
    } else {
        hover.pilot
    };

    let f = transform.rotation.front;
    let heading = normalize_or(Vec3::new(f.x, 0.0, f.z), Vec3::new(0.0, 0.0, 1.0));
    let (hx, hz) = (heading.x, heading.z);
    let (rx, rz) = (hz, -hx);

    let (height, grad, open_terrain) = match ground {
        Some(g) => {
            let (height, _) = g.floor(pos);
            let open = g.sample(pos).open;
            (height, g.ride_gradient(pos, height), open)
        }
        None => (0.0, (0.0, 0.0), true),
    };
    let (rise, wave_grad) = match ground {
        Some(g) => (
            g.rise_rate(pos.x, pos.z, pos.y),
            g.quake_gradient(pos.x, pos.z, pos.y),
        ),
        None => (0.0, (0.0, 0.0)),
    };
    let ceiling_limit = ground.and_then(|g| g.sample(pos).ceiling);
    let normal = floor_normal(grad);
    let clearance = pos.y - height;
    let range = p.altitude * tuning.hover_range_factor;
    let in_range = clearance <= range;
    let wall_contact = normal.y < tuning.wall.wall_normal_y.hmin(tuning.slide_normal_y);
    let wall_flight = wall_contact
        && !frozen
        && p.accel_jump > 0.0
        && (pilot.jump || hover.jumping || hover.burn_ticks > 0);
    let supported = in_range && !wall_flight;
    let control = if !supported {
        tuning.air_control
    } else if tuning.thrust_fade >= 0.5 && range > p.altitude && normal.y >= tuning.slide_normal_y {
        let above = ((clearance - p.altitude) / (range - p.altitude)).hclamp(0.0, 1.0);
        1.0 - (1.0 - tuning.air_control) * above
    } else {
        1.0
    };
    let slope_thrust = in_range && tuning.slope_thrust >= 0.5;
    let p = if slope_thrust {
        HoverClass {
            accel_thrust: p.accel_thrust * normal.y.hmax(0.0),
            ..p
        }
    } else {
        p
    };

    let mut v = hover.velocity;
    if supported && open_terrain && !frozen && !slope_thrust && normal.y >= tuning.slide_normal_y {
        let climbing = v.x * normal.x + v.z * normal.z < 0.0;
        let k = if climbing {
            tuning.slope_climb_gravity
        } else {
            tuning.slope_descent_gravity
        };
        v.x += tuning.gravity * k * normal.x * dt;
        v.z += tuning.gravity * k * normal.z * dt;
    }
    let (mut uf, mut ur) = (v.x * hx + v.z * hz, v.x * rx + v.z * rz);
    let turbo_on = if pilot.manual { pilot.turbo } else { hover.turbo };
    let limit_f = p.veloc_forward * if turbo_on { tuning.turbo_top_speed } else { 1.0 };
    let throttle = if pilot.manual && pilot.turbo {
        1.0
    } else {
        pilot.throttle
    };
    let want_f = if throttle >= 0.0 {
        throttle * limit_f
    } else {
        throttle * p.veloc_reverse
    };
    let speed = (uf * uf + ur * ur).hsqrt();
    let sliding = in_range && normal.y < tuning.slide_normal_y;
    let fric_of = |stop: f32| {
        if sliding {
            0.0
        } else {
            coast_friction(&p, speed, control, stop, tuning)
        }
    };
    let fric = fric_of(if uf >= 0.0 {
        tuning.coast_stop
    } else {
        tuning.coast_stop_side
    });
    let fric_side = fric_of(tuning.coast_stop_side);
    let (throttle_on, strafe_on) = (
        throttle.abs() > tuning.axis_epsilon,
        pilot.strafe.abs() > tuning.axis_epsilon,
    );
    let shed = if p.altitude > 0.0 {
        hover.params.accel_brake * tuning.shed_factor
    } else {
        p.accel_brake
    };
    let slip = |f: f32| {
        if sliding || throttle_on == strafe_on {
            f
        } else {
            f.hmax(shed * control)
        }
    };
    let (fric_f, fric_r) = (
        if strafe_on { slip(fric) } else { fric },
        if throttle_on { slip(fric_side) } else { fric_side },
    );
    let scaled = player && tuning.input_scaled_thrust >= 0.5;
    let (mut drive_f, drive_r) = if scaled {
        (throttle.abs().hmin(1.0), pilot.strafe.abs().hmin(1.0))
    } else {
        (1.0, 1.0)
    };
    if scaled && !turbo_on && !sliding && throttle > 0.0 && uf >= 0.0 && uf < want_f {
        let drag_rate = tuning.air_drag * tuning.quadratic_drag;
        let top = if tuning.universal_drag >= 0.5 && drag_rate > 0.0 {
            p.veloc_forward.hmin((p.accel_thrust / drag_rate).hsqrt())
        } else {
            p.veloc_forward
        };
        let full = top * tuning.normal_launch_full_speed;
        let progress = if full > 0.0 { (speed / full).hmin(1.0) } else { 1.0 };
        drive_f *= tuning.normal_launch_start + (1.0 - tuning.normal_launch_start) * progress;
    }
    let want_r = pilot.strafe * p.veloc_strafe;
    let (uf0, ur0) = (uf, ur);
    uf = axis_speed(
        AxisStep {
            speed: uf,
            wanted: want_f,
            limits: [limit_f, p.veloc_reverse],
            friction: fric_f,
            shed,
            control,
            strafe: false,
            drive: drive_f,
        },
        &p,
        tuning,
    );
    ur = axis_speed(
        AxisStep {
            speed: ur,
            wanted: want_r,
            limits: [p.veloc_strafe, p.veloc_strafe],
            friction: fric_r,
            shed,
            control,
            strafe: true,
            drive: drive_r,
        },
        &p,
        tuning,
    );
    if player && tuning.shared_thrust >= 0.5 && throttle_on && strafe_on {
        let (df, dr) = (uf - uf0, ur - ur0);
        let gaining =
            |d: f32, u0: f32, want: f32| d * want > 0.0 && u0 * want >= 0.0 && u0.abs() < want.abs();
        if gaining(df, uf0, want_f) && gaining(dr, ur0, want_r) {
            let budget = p.accel_thrust * drive_f.hmax(drive_r) * control * dt;
            let len = (df * df + dr * dr).hsqrt();
            if len > budget {
                let k = budget / len;
                uf = uf0 + df * k;
                ur = ur0 + dr * k;
            }
        }
    }
    if tuning.diagonal_speed_cap >= 0.5 && throttle_on && strafe_on {
        let cap = if throttle > 0.0 { limit_f } else { p.veloc_reverse }.hmax(p.veloc_strafe);
        let sp2 = uf * uf + ur * ur;
        if sp2 > cap * cap {
            let k = cap / sp2.hsqrt();
            uf *= k;
            ur *= k;
        }
    }
    v.x = hx * uf + rx * ur;
    v.z = hz * uf + rz * ur;
    if in_range && (normal.y < tuning.slide_normal_y || slope_thrust) {
        v.x += tuning.gravity * tuning.slope_gravity * normal.x * dt;
        v.z += tuning.gravity * tuning.slope_gravity * normal.z * dt;
    }

    let can_jump = p.accel_jump > 0.0 && !frozen;
    if pilot.jump && hover.jump_armed && can_jump {
        hover.burn_ticks = tuning.jump_min_burn_ticks.round().hclamp(0.0, 255.0) as u8;
        v.y += tuning.jump_impulse;
    }
    if !can_jump {
        hover.burn_ticks = 0;
    }
    hover.jump_armed = !pilot.jump;
    hover.airborne = can_jump && (pilot.jump || hover.burn_ticks > 0);
    hover.burn_ticks = hover.burn_ticks.saturating_sub(1);
    if hover.airborne {
        hover.jumping = true;
    } else if !can_jump || (clearance <= p.altitude && v.y <= 0.0) {
        hover.jumping = false;
    }
    if in_range && rise > tuning.throw_rise {
        hover.thrown = true;
    } else if hover.thrown && clearance <= p.altitude.hmax(0.0) && v.y <= 0.0 && rise <= 0.0 {
        hover.thrown = false;
    }
    let jet = if hover.airborne {
        jet_accel(&p, clearance, tuning)
    } else {
        0.0
    };
    let jet_up = normalize_or(transform.rotation.up, Vec3::new(0.0, 1.0, 0.0));
    v.x += jet * jet_up.x * dt;
    v.z += jet * jet_up.z * dt;
    let jet = jet * jet_up.y;
    let ay = if in_range {
        let zeta = if player {
            tuning.hover_zeta
        } else {
            tuning.ai_hover_zeta
        };

        let rate = if tuning.hover_damp_clearance_rate >= 0.5 && !sliding {
            v.y - (grad.0 * v.x + grad.1 * v.z)
        } else {
            v.y
        };
        let rate = rate - rise;
        let lift_floor = match ground {
            Some(g)
                if tuning.ground_lookahead > 0.0
                    && open_terrain
                    && !hover.jumping
                    && !hover.thrown
                    && !sliding =>
            {
                let (dx, dz) = (v.x * tuning.ground_lookahead, v.z * tuning.ground_lookahead);
                let ahead_at = Vec3::new(pos.x + dx, pos.y, pos.z + dz);
                let (ahead, ahead_grad) = g.floor(ahead_at);
                let open_ahead = g.sample(ahead_at).open;
                let ny = tuning.slide_normal_y.hclamp(tuning.lookahead_min_normal_y, 1.0);
                let max_rise = (1.0 - ny * ny).hsqrt() / ny * (dx * dx + dz * dz).hsqrt();
                let reach = (dx * dx + dz * dz).hsqrt();
                let mut rideable =
                    floor_normal(ahead_grad).y >= tuning.slide_normal_y && reach > tuning.lookahead_min_reach;
                if rideable {
                    let (ux, uz) = (
                        dx / reach * tuning.lookahead_probe,
                        dz / reach * tuning.lookahead_probe,
                    );
                    let steepest = max_rise / reach + tuning.lookahead_slope_slack;
                    let mut last = height;
                    let samples = tuning.lookahead_samples.round().hclamp(1.0, 64.0) as u8;
                    let fraction = 1.0 / f32::from(samples);
                    for i in 1..=samples {
                        let f = f32::from(i) * fraction;
                        let (x, z) = (pos.x + dx * f, pos.z + dz * f);
                        let h = g.height(x, z);
                        let local = (g.height(x + ux, z + uz) - g.height(x - ux, z - uz))
                            / (2.0 * tuning.lookahead_probe);
                        rideable &= h - last <= steepest * reach * fraction && local <= steepest;
                        last = h;
                    }
                }
                if open_ahead && ahead > height && rideable && ahead - height <= max_rise {
                    ahead.hmin(height + p.altitude)
                } else {
                    height
                }
            }
            _ => height,
        };
        let lift = ground_spring(
            pos.y - lift_floor,
            rate,
            p.altitude,
            tuning.hover_omega,
            zeta,
            tuning.gravity,
        );
        let lift = if hover.jumping || hover.thrown || tuning.hover_lift_no_pull >= 0.5 {
            lift.hmax(0.0)
        } else {
            lift
        };
        if hover.thrown {
            v.x -= lift * wave_grad.0 * tuning.wave_push * dt;
            v.z -= lift * wave_grad.1 * tuning.wave_push * dt;
        }
        lift - tuning.gravity + jet
    } else {
        jet - tuning.gravity
    };
    v.y += ay * dt;
    let drag = if tuning.universal_drag >= 0.5 {
        (tuning.air_drag * v.y * v.y.abs() * tuning.quadratic_drag * dt).hclamp(-v.y.abs(), v.y.abs())
    } else {
        quad_drag(v.y, limit_f, &p) * tuning.quadratic_drag * dt
    };
    v.y -= drag;

    let omega = if tuning.turn_blend_input >= 0.5 {
        p.omega_blend(throttle.abs().hmax(pilot.strafe.abs()).hmin(1.0))
    } else {
        p.omega_at((uf * uf + ur * ur).hsqrt())
    };
    let target_yaw = yaw_command.unwrap_or(pilot.turn * omega);
    let steering = yaw_command.map_or(pilot.turn != 0.0, |yaw| yaw != 0.0);
    let key = if yaw_command.is_some() {
        1.0
    } else if steering {
        tuning.keyboard_yaw_ramp_factor
    } else {
        tuning.keyboard_yaw_damp_factor
    };
    let drive = throttle.abs().hmax(pilot.strafe.abs()).hmin(1.0);
    let ramp = if yaw_command.is_some() || !player {
        1.0
    } else {
        tuning.yaw_ramp_rest_factor + (tuning.yaw_ramp_drive_factor - tuning.yaw_ramp_rest_factor) * drive
    };
    let alpha = key * ramp * if steering { p.alpha_steer } else { p.alpha_damp };
    hover.yaw_rate += (target_yaw - hover.yaw_rate) * (alpha * dt).hmin(1.0);
    if frozen {
        hover.yaw_rate = 0.0;
    }
    let (s, c) = sin_cos_small(hover.yaw_rate * dt);
    let new_heading = normalize_or(Vec3::new(hx * c + hz * s, 0.0, hz * c - hx * s), heading);

    v = clean_velocity(v, non_finite);
    if frozen {
        v.x = 0.0;
        v.z = 0.0;
    }
    pos.x += v.x * dt;
    pos.y += v.y * dt;
    pos.z += v.z * dt;
    if let Some(g) = ground {
        let (x0, x1, z0, z1) = g.bounds();
        if pos.x < x0 || pos.x > x1 {
            pos.x = pos.x.hclamp(x0, x1);
            v.x = 0.0;
        }
        if pos.z < z0 || pos.z > z1 {
            pos.z = pos.z.hclamp(z0, z1);
            v.z = 0.0;
        }
    }
    apply_ceiling(&mut pos, &mut v, ceiling_limit);

    let mut hit = GroundHit::default();
    let (height, grad, tilt_grad) = if let Some(g) = ground {
        let mut body = SlideBody {
            start: transform.position,
            position: pos,
            velocity: v,
            rest: if hover.jumping || hover.thrown || !in_range {
                Some(pos.y - p.altitude)
            } else {
                None
            },
            speed_cap: limit_f.hmax(p.veloc_strafe),
        };
        let wall = TerrainWallParams {
            wall_normal_y: tuning.wall.wall_normal_y.hmin(tuning.slide_normal_y),
            ..tuning.wall
        };
        let slide = terrain_wall_slide(g, &mut body, &wall);
        pos = body.position;
        v = body.velocity;
        hit.terrain = slide.hit_speed;
        (
            slide.floor,
            (slide.gradient[0], slide.gradient[1]),
            (slide.tilt[0], slide.tilt[1]),
        )
    } else {
        (0.0, (0.0, 0.0), (0.0, 0.0))
    };
    let tilt_grad = if tuning.footprint_tilt >= 0.5 {
        tilt_grad
    } else {
        grad
    };
    let n = floor_normal(grad);
    let rise_now = match ground {
        Some(g) => g.rise_rate(pos.x, pos.z, pos.y),
        None => 0.0,
    };
    let into = v.x * n.x + (v.y - rise_now) * n.y + v.z * n.z;
    if !in_range && pos.y - height <= range {
        hit.fall = (-into).hmax(0.0);
    }
    if pos.y < height {
        pos.y = height;
        if into < 0.0 {
            if n.y < tuning.slide_normal_y {
                hit.terrain = hit.terrain.hmax(-into);
            }
            v = Vec3::new(v.x - n.x * into, v.y - n.y * into, v.z - n.z * into);
        }
    }
    apply_ceiling(&mut pos, &mut v, ceiling_limit);

    let (nh_x, nh_z) = (new_heading.x, new_heading.z);
    let (slope_f, slope_r) = if in_range {
        (
            tilt_grad.0 * nh_x + tilt_grad.1 * nh_z,
            tilt_grad.0 * nh_z - tilt_grad.1 * nh_x,
        )
    } else {
        (0.0, 0.0)
    };
    let slope_of = |s: f32| {
        let s = s.hclamp(-tuning.lean_component_limit, tuning.lean_component_limit);
        s / (1.0 - s * s).hsqrt()
    };
    let thrust_lean =
        slope_of(p.pitch_thrust * throttle * if turbo_on { tuning.turbo_pitch_factor } else { 1.0 });
    let active_pitch = hover.jumping || !in_range || wall_contact;
    let pitch_control = if active_pitch { pilot.aim } else { 0.0 };
    let pitch_weight = pitch_control.abs();
    let pitch_limit = tuning.max_tilt.hmax(thrust_lean.abs());
    let passive_pitch = (slope_f - thrust_lean).hclamp(-pitch_limit, pitch_limit);
    let pitch_target = passive_pitch * (1.0 - pitch_weight) + pitch_control * tuning.air_pitch_limit;
    let moving_turn = if omega > 0.0 && p.veloc_forward > 0.0 {
        (hover.yaw_rate / omega).hclamp(-1.0, 1.0) * (speed / p.veloc_forward).hmin(1.0)
    } else {
        0.0
    };
    let strafe_lean = if tuning.roll_by_velocity >= 0.5 {
        ((v.x * nh_z - v.z * nh_x) / p.veloc_strafe.hmax(tuning.min_strafe_limit)).hclamp(-1.0, 1.0)
    } else {
        pilot.strafe
    };
    let bank_lean = slope_of(p.roll_strafe * strafe_lean + p.roll_steer * moving_turn);
    let roll_limit = tuning.max_tilt.hmax(bank_lean.abs());
    let roll_target = (slope_r - bank_lean).hclamp(-roll_limit, roll_limit);
    let (w, z) = (tuning.tilt_omega, tuning.tilt_zeta);
    let recover = tuning.policy.non_finite == HoverNonFinite::Recover;
    let swing = |tilt: &mut f32, rate: &mut f32, target: f32| {
        *rate += (w * w * (target - *tilt) - 2.0 * z * w * *rate) * dt;
        *tilt += *rate * dt;
        if (target - *tilt).abs() < tuning.tilt_position_epsilon && rate.abs() < tuning.tilt_rate_epsilon {
            (*tilt, *rate) = (target, 0.0);
        }
        if recover && !(tilt.is_finite() && rate.is_finite()) {
            (*tilt, *rate) = (target, 0.0);
        }
    };
    let untouched = [hover.pitch, hover.roll, hover.pitch_rate, hover.roll_rate] == [0.0; 4];
    if untouched && hover.velocity == Vec3::ZERO {
        hover.pitch = slope_f.hclamp(-tuning.max_tilt, tuning.max_tilt);
        hover.roll = slope_r.hclamp(-tuning.max_tilt, tuning.max_tilt);
    }
    swing(&mut hover.pitch, &mut hover.pitch_rate, pitch_target);
    swing(&mut hover.roll, &mut hover.roll_rate, roll_target);

    let front = normalize_or(Vec3::new(nh_x, hover.pitch, nh_z), Vec3::new(nh_x, 0.0, nh_z));
    let right_raw = Vec3::new(nh_z, hover.roll, -nh_x);
    let up = normalize_or(cross(front, right_raw), Vec3::new(0.0, 1.0, 0.0));
    let right = cross(up, front);

    let mut v = clean_velocity(v, non_finite);
    let speed2 = v.x * v.x + v.y * v.y + v.z * v.z;
    if speed2 > tuning.craft_max_speed * tuning.craft_max_speed {
        let scale = tuning.craft_max_speed / speed2.hsqrt();
        v = Vec3::new(v.x * scale, v.y * scale, v.z * scale);
    }
    hover.velocity = v;
    transform.position = pos;
    transform.rotation = Basis3 { right, up, front };
    let finite = |v: f32| if v.is_finite() { v } else { 0.0 };
    GroundHit {
        fall: finite(hit.fall),
        terrain: finite(hit.terrain),
    }
}
