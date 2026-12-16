// SPDX-License-Identifier: MPL-2.0
//! Full-state differential streams over slopes, creases, layered floors and moving ground.
//!
//! The reference keeps the integrator expressions and branch order. Its settings and query
//! calls are mechanically lifted to the neutral parameter family; it retains the inline wall
//! algorithm, while the runtime law calls the shared wall-slide module.

#[path = "support/hover_ground.rs"]
mod ground;
#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::hover::{
    HoverClass, HoverInput, HoverParams, HoverPilot, HoverRules, HoverState, step_hover,
};
use regia_phys_core::linalg::Vec3;
use regia_phys_core::state::snapshot;

#[allow(
    clippy::disallowed_methods,
    reason = "test-only reference float operations; ADR-15417"
)]
mod source {
    use regia_phys_core::hover::{
        GroundHit, HoverClass as HoverParams, HoverGround, HoverPilot, HoverSample, HoverState,
    };
    use regia_phys_core::linalg::Vec3;
    use regia_phys_core::portable::{exp_neg, sin_cos_small, vec::toward_zero};
    use regia_phys_core::query::floor::SurfaceTag;
    use regia_phys_core::types::{Basis3, BasisPose};
    pub(super) struct HoverTuning(pub regia_phys_core::hover::HoverParams);
    impl core::ops::Deref for HoverTuning {
        type Target = regia_phys_core::hover::HoverParams;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }
    impl HoverTuning {
        fn params(&self, p: HoverParams) -> HoverParams {
            let p = self.class_override.unwrap_or(p);
            HoverParams {
                accel_brake: p.accel_brake * self.brake_factor,
                ..p
            }
        }
    }
    const DT: f32 = 1.0 / 60.0;

    fn apply_ceiling(pos: &mut Vec3, v: &mut Vec3, limit: Option<f32>) {
        let Some(limit) = limit else {
            return;
        };
        if !limit.is_finite() || !matches!(pos.y.partial_cmp(&limit), Some(std::cmp::Ordering::Greater)) {
            return;
        }
        pos.y = limit;
        if v.y > 0.0 {
            v.y = 0.0;
        }
    }
    pub(super) struct Ground<'a> {
        pub query: &'a dyn HoverGround,
    }
    impl Ground<'_> {
        fn sample(&self, p: Vec3) -> HoverSample {
            self.query.hover_sample(p).unwrap_or(HoverSample {
                height: f32::MIN,
                gradient: [0.0; 2],
                ride: [0.0; 2],
                tilt: [0.0; 2],
                open: false,
                rise: 0.0,
                wave: [0.0; 2],
                tag: SurfaceTag::Ground(0),
                ceiling: None,
            })
        }
        fn floor(&self, p: Vec3) -> (f32, (f32, f32)) {
            let s = self.sample(p);
            (s.height, (s.gradient[0], s.gradient[1]))
        }
        fn floor_after_motion(&self, a: Vec3, b: Vec3) -> (f32, (f32, f32)) {
            let s = self
                .query
                .hover_after_motion(a, b)
                .unwrap_or_else(|| self.sample(b));
            (s.height, (s.gradient[0], s.gradient[1]))
        }
        fn floor_and_tilt_after_motion(&self, a: Vec3, b: Vec3) -> (f32, (f32, f32), (f32, f32)) {
            let s = self
                .query
                .hover_after_motion(a, b)
                .unwrap_or_else(|| self.sample(b));
            (s.height, (s.gradient[0], s.gradient[1]), (s.tilt[0], s.tilt[1]))
        }
        fn height(&self, x: f32, z: f32) -> f32 {
            self.query.raw_ground([x, z]).expect("valid test data").y
        }
        fn ride_gradient(&self, p: Vec3, _h: f32) -> (f32, f32) {
            let s = self.sample(p);
            (s.ride[0], s.ride[1])
        }
        fn rise_rate(&self, p: Vec3) -> f32 {
            self.sample(p).rise
        }
        fn quake_gradient(&self, p: Vec3) -> (f32, f32) {
            let s = self.sample(p);
            (s.wave[0], s.wave[1])
        }
        fn bounds(&self) -> (f32, f32, f32, f32) {
            let b = self
                .query
                .hover_bounds()
                .unwrap_or([f32::MIN, f32::MAX, f32::MIN, f32::MAX]);
            (b[0], b[1], b[2], b[3])
        }
    }
    fn normalize_or(v: Vec3, fallback: Vec3) -> Vec3 {
        let len2 = v.x * v.x + v.y * v.y + v.z * v.z;
        if len2.is_finite() && len2 > 1e-12 {
            let inv = 1.0 / len2.sqrt();
            Vec3::new(v.x * inv, v.y * inv, v.z * inv)
        } else {
            fallback
        }
    }
    fn cross(a: Vec3, b: Vec3) -> Vec3 {
        Vec3::new(
            a.y * b.z - a.z * b.y,
            a.z * b.x - a.x * b.z,
            a.x * b.y - a.y * b.x,
        )
    }
    fn floor_normal(g: (f32, f32)) -> Vec3 {
        let inv = 1.0 / (1.0 + g.0 * g.0 + g.1 * g.1).sqrt();
        Vec3::new(-g.0 * inv, inv, -g.1 * inv)
    }
    fn finite_velocity(v: Vec3) -> Vec3 {
        let f = |x: f32| if x.is_finite() { x } else { 0.0 };
        Vec3::new(f(v.x), f(v.y), f(v.z))
    }
    fn quad_drag(u: f32, limit: f32, p: &HoverParams) -> f32 {
        if limit > 0.0 {
            p.accel_thrust * u * u.abs() / (limit * limit)
        } else {
            0.0
        }
    }

    fn coast_friction(p: &HoverParams, speed: f32, control: f32, stop: f32, tuning: &HoverTuning) -> f32 {
        let edge = p.veloc_forward * tuning.coast_stop_edge_mult;
        if edge <= 0.0 {
            return 0.0;
        }
        stop * control * (1.0 - speed / edge).max(0.0)
    }

    #[expect(clippy::too_many_arguments, reason = "reference axis signature; ADR-15417")]
    fn axis_speed(
        u: f32,
        want: f32,
        limit_pos: f32,
        limit_neg: f32,
        fric: f32,
        p: &HoverParams,
        shed: f32,
        control: f32,
        strafe_axis: bool,
        drive: f32,
        tuning: &HoverTuning,
    ) -> f32 {
        let limit = if u >= 0.0 { limit_pos } else { limit_neg };
        let drag = if tuning.universal_drag >= 0.5 && !strafe_axis && u >= 0.0 {
            (tuning.air_drag * u * u * tuning.quadratic_drag * control * DT).min(u)
        } else {
            tuning.drag_fraction * quad_drag(u, limit, p) * tuning.quadratic_drag * control * DT
        };
        if want == 0.0 {
            return toward_zero(u - drag, fric * DT);
        }
        let sign = if want > 0.0 { 1.0 } else { -1.0 };
        if u != 0.0 && (u > 0.0) != (want > 0.0) {
            let budget = drag.abs() + p.accel_brake * control * DT + fric * DT;
            if u.abs() >= budget {
                return toward_zero(u, budget);
            }
            let rest = 1.0 - u.abs() / budget;
            let push = if strafe_axis { tuning.strafe_thrust } else { 1.0 };
            let u = sign * push * drive * p.accel_thrust * control * DT * rest;
            return if u * sign > want * sign { want } else { u };
        }
        if u * sign >= want * sign {
            return want + toward_zero(u - want, shed * control * DT);
        }
        if strafe_axis {
            let u = u + sign * tuning.strafe_thrust * drive * p.accel_thrust * control * DT;
            return if u * sign > want * sign { want } else { u };
        }
        let u = u + sign * drive * p.accel_thrust * control * DT - drag;
        if u * sign > want * sign { want } else { u }
    }

    fn jet_accel(p: &HoverParams, clearance: f32, tuning: &HoverTuning) -> f32 {
        let fade = if tuning.jump_jet_fade_per_altitude >= 0.5 {
            tuning.jump_jet_fade * p.altitude
        } else {
            tuning.jump_jet_fade
        };
        if fade <= 0.0 {
            return 0.0;
        }
        tuning.jump_jet_gain * p.accel_jump * exp_neg((clearance - p.altitude) / fade)
    }
    pub(super) fn step_craft_tuned(
        transform: &mut BasisPose,
        hover: &mut HoverState,
        ground: Option<&Ground<'_>>,
        frozen: bool,
        tuning: &HoverTuning,
        yaw_command: Option<f32>,
        player: Option<bool>,
    ) -> GroundHit {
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
            Some(g) => (g.rise_rate(pos), g.quake_gradient(pos)),
            None => (0.0, (0.0, 0.0)),
        };
        let ceiling_limit = ground.and_then(|g| g.sample(pos).ceiling);
        let normal = floor_normal(grad);
        let clearance = pos.y - height;
        let range = p.altitude * tuning.hover_range_factor;
        let in_range = clearance <= range;
        let wall_contact = normal.y < tuning.wall.wall_normal_y.min(tuning.slide_normal_y);
        let wall_flight = wall_contact
            && !frozen
            && p.accel_jump > 0.0
            && (pilot.jump || hover.jumping || hover.burn_ticks > 0);
        let supported = in_range && !wall_flight;
        let control = if !supported {
            tuning.air_control
        } else if tuning.thrust_fade >= 0.5 && range > p.altitude && normal.y >= tuning.slide_normal_y {
            let above = ((clearance - p.altitude) / (range - p.altitude)).clamp(0.0, 1.0);
            1.0 - (1.0 - tuning.air_control) * above
        } else {
            1.0
        };
        let slope_thrust = in_range && tuning.slope_thrust >= 0.5;
        let p = if slope_thrust {
            HoverParams {
                accel_thrust: p.accel_thrust * normal.y.max(0.0),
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
            v.x += tuning.gravity * k * normal.x * DT;
            v.z += tuning.gravity * k * normal.z * DT;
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
        let speed = (uf * uf + ur * ur).sqrt();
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
                f.max(shed * control)
            }
        };
        let (fric_f, fric_r) = (
            if strafe_on { slip(fric) } else { fric },
            if throttle_on { slip(fric_side) } else { fric_side },
        );
        let scaled = player && tuning.input_scaled_thrust >= 0.5;
        let (mut drive_f, drive_r) = if scaled {
            (throttle.abs().min(1.0), pilot.strafe.abs().min(1.0))
        } else {
            (1.0, 1.0)
        };
        if scaled && !turbo_on && !sliding && throttle > 0.0 && uf >= 0.0 && uf < want_f {
            let drag_rate = tuning.air_drag * tuning.quadratic_drag;
            let top = if tuning.universal_drag >= 0.5 && drag_rate > 0.0 {
                p.veloc_forward.min((p.accel_thrust / drag_rate).sqrt())
            } else {
                p.veloc_forward
            };
            let full = top * tuning.normal_launch_full_speed;
            let progress = if full > 0.0 { (speed / full).min(1.0) } else { 1.0 };
            drive_f *= tuning.normal_launch_start + (1.0 - tuning.normal_launch_start) * progress;
        }
        let want_r = pilot.strafe * p.veloc_strafe;
        let (uf0, ur0) = (uf, ur);
        uf = axis_speed(
            uf,
            want_f,
            limit_f,
            p.veloc_reverse,
            fric_f,
            &p,
            shed,
            control,
            false,
            drive_f,
            tuning,
        );
        ur = axis_speed(
            ur,
            want_r,
            p.veloc_strafe,
            p.veloc_strafe,
            fric_r,
            &p,
            shed,
            control,
            true,
            drive_r,
            tuning,
        );
        if player && tuning.shared_thrust >= 0.5 && throttle_on && strafe_on {
            let (df, dr) = (uf - uf0, ur - ur0);
            let gaining =
                |d: f32, u0: f32, want: f32| d * want > 0.0 && u0 * want >= 0.0 && u0.abs() < want.abs();
            if gaining(df, uf0, want_f) && gaining(dr, ur0, want_r) {
                let budget = p.accel_thrust * drive_f.max(drive_r) * control * DT;
                let len = (df * df + dr * dr).sqrt();
                if len > budget {
                    let k = budget / len;
                    uf = uf0 + df * k;
                    ur = ur0 + dr * k;
                }
            }
        }
        if tuning.diagonal_speed_cap >= 0.5 && throttle_on && strafe_on {
            let cap = if throttle > 0.0 { limit_f } else { p.veloc_reverse }.max(p.veloc_strafe);
            let sp2 = uf * uf + ur * ur;
            if sp2 > cap * cap {
                let k = cap / sp2.sqrt();
                uf *= k;
                ur *= k;
            }
        }
        v.x = hx * uf + rx * ur;
        v.z = hz * uf + rz * ur;
        if in_range && (normal.y < tuning.slide_normal_y || slope_thrust) {
            v.x += tuning.gravity * tuning.slope_gravity * normal.x * DT;
            v.z += tuning.gravity * tuning.slope_gravity * normal.z * DT;
        }

        let can_jump = p.accel_jump > 0.0 && !frozen;
        if pilot.jump && hover.jump_armed && can_jump {
            hover.burn_ticks = tuning.jump_min_burn_ticks.round().clamp(0.0, 255.0) as u8;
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
        } else if hover.thrown && clearance <= p.altitude.max(0.0) && v.y <= 0.0 && rise <= 0.0 {
            hover.thrown = false;
        }
        let jet = if hover.airborne {
            jet_accel(&p, clearance, tuning)
        } else {
            0.0
        };
        let jet_up = normalize_or(transform.rotation.up, Vec3::new(0.0, 1.0, 0.0));
        v.x += jet * jet_up.x * DT;
        v.z += jet * jet_up.z * DT;
        let jet = jet * jet_up.y;
        let ay = if in_range {
            let k = tuning.hover_omega * tuning.hover_omega;
            let zeta = if player {
                tuning.hover_zeta
            } else {
                tuning.ai_hover_zeta
            };
            let c = 2.0 * zeta * tuning.hover_omega;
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
                    let ny = tuning.slide_normal_y.clamp(tuning.lookahead_min_normal_y, 1.0);
                    let max_rise = (1.0 - ny * ny).sqrt() / ny * (dx * dx + dz * dz).sqrt();
                    let reach = (dx * dx + dz * dz).sqrt();
                    let mut rideable = floor_normal(ahead_grad).y >= tuning.slide_normal_y
                        && reach > tuning.lookahead_min_reach;
                    if rideable {
                        let (ux, uz) = (
                            dx / reach * tuning.lookahead_probe,
                            dz / reach * tuning.lookahead_probe,
                        );
                        let steepest = max_rise / reach + tuning.lookahead_slope_slack;
                        let mut last = height;
                        let samples = tuning.lookahead_samples.round().clamp(1.0, 64.0) as u8;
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
                        ahead.min(height + p.altitude)
                    } else {
                        height
                    }
                }
                _ => height,
            };
            let lift = tuning.gravity + k * (p.altitude - (pos.y - lift_floor)) - c * rate;
            let lift = if hover.jumping || hover.thrown || tuning.hover_lift_no_pull >= 0.5 {
                lift.max(0.0)
            } else {
                lift
            };
            if hover.thrown {
                v.x -= lift * wave_grad.0 * tuning.wave_push * DT;
                v.z -= lift * wave_grad.1 * tuning.wave_push * DT;
            }
            lift - tuning.gravity + jet
        } else {
            jet - tuning.gravity
        };
        v.y += ay * DT;
        let drag = if tuning.universal_drag >= 0.5 {
            (tuning.air_drag * v.y * v.y.abs() * tuning.quadratic_drag * DT).clamp(-v.y.abs(), v.y.abs())
        } else {
            quad_drag(v.y, limit_f, &p) * tuning.quadratic_drag * DT
        };
        v.y -= drag;

        let omega = if tuning.turn_blend_input >= 0.5 {
            p.omega_blend(throttle.abs().max(pilot.strafe.abs()).min(1.0))
        } else {
            p.omega_at((uf * uf + ur * ur).sqrt())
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
        let drive = throttle.abs().max(pilot.strafe.abs()).min(1.0);
        let ramp = if yaw_command.is_some() || !player {
            1.0
        } else {
            tuning.yaw_ramp_rest_factor + (tuning.yaw_ramp_drive_factor - tuning.yaw_ramp_rest_factor) * drive
        };
        let alpha = key * ramp * if steering { p.alpha_steer } else { p.alpha_damp };
        hover.yaw_rate += (target_yaw - hover.yaw_rate) * (alpha * DT).min(1.0);
        if frozen {
            hover.yaw_rate = 0.0;
        }
        let (s, c) = sin_cos_small(hover.yaw_rate * DT);
        let new_heading = normalize_or(Vec3::new(hx * c + hz * s, 0.0, hz * c - hx * s), heading);

        v = finite_velocity(v);
        if frozen {
            v.x = 0.0;
            v.z = 0.0;
        }
        pos.x += v.x * DT;
        pos.y += v.y * DT;
        pos.z += v.z * DT;
        if let Some(g) = ground {
            let (x0, x1, z0, z1) = g.bounds();
            if pos.x < x0 || pos.x > x1 {
                pos.x = pos.x.clamp(x0, x1);
                v.x = 0.0;
            }
            if pos.z < z0 || pos.z > z1 {
                pos.z = pos.z.clamp(z0, z1);
                v.z = 0.0;
            }
        }
        apply_ceiling(&mut pos, &mut v, ceiling_limit);

        let mut hit = GroundHit::default();
        let (mut height, mut grad, mut tilt_grad) = match ground {
            Some(g) => g.floor_and_tilt_after_motion(transform.position, pos),
            None => (0.0, (0.0, 0.0), (0.0, 0.0)),
        };
        let wall_normal = floor_normal(grad);
        if let Some(g) = ground
            && wall_normal.y < tuning.wall.wall_normal_y.min(tuning.slide_normal_y)
            && grad.0 * v.x + grad.1 * v.z > 0.0
        {
            let flying = hover.jumping || hover.thrown || !in_range;
            let rest = if flying { pos.y - p.altitude } else { f32::MIN };
            let floor_limit = g.floor(transform.position).0.max(rest);
            if height > floor_limit {
                let start = transform.position;
                let (dx, dz) = (pos.x - start.x, pos.z - start.z);
                let (mut lo, mut hi) = (0.0f32, 1.0f32);
                for _ in 0..tuning.wall.bisect[0] {
                    let t = (lo + hi) * 0.5;
                    let q = Vec3::new(start.x + dx * t, pos.y, start.z + dz * t);
                    if g.floor_after_motion(start, q).0 <= floor_limit {
                        lo = t;
                    } else {
                        hi = t;
                    }
                }
                pos.x = start.x + dx * lo;
                pos.z = start.z + dz * lo;
                let across = (wall_normal.x * wall_normal.x + wall_normal.z * wall_normal.z).sqrt();
                let (nx, nz) = (wall_normal.x / across, wall_normal.z / across);
                let into_wall = v.x * nx + v.z * nz;
                hit.terrain = (-into_wall).max(0.0);
                v.x -= nx * into_wall;
                v.z -= nz * into_wall;
                let along = (v.x * v.x + v.z * v.z).sqrt();
                if along > tuning.wall.min_travel && hit.terrain > 0.0 {
                    let keep = 1.0 - (tuning.wall.along_face_loss * hit.terrain).min(along) / along;
                    v.x *= keep;
                    v.z *= keep;
                }
                let cap = limit_f.max(p.veloc_strafe);
                let flat = (v.x * v.x + v.z * v.z).sqrt();
                if flat > cap {
                    v.x *= cap / flat;
                    v.z *= cap / flat;
                }
                let (tx, tz) = (dx * (1.0 - lo), dz * (1.0 - lo));
                let normal_travel = tx * nx + tz * nz;
                let (tx, tz) = (tx - nx * normal_travel, tz - nz * normal_travel);
                let slide = Vec3::new(pos.x + tx, pos.y, pos.z + tz);
                let slide_limit =
                    floor_limit + tuning.wall.limit_slack + tuning.wall.limit_rel * floor_limit.abs();
                let len = (tx * tx + tz * tz).sqrt();
                let climb = tuning.wall.slide_rise * len;
                let fits = |q: Vec3, t: f32| g.floor_after_motion(start, q).0 <= slide_limit + climb * t;
                let ground_limit = g.floor(start).0 + tuning.wall.limit_slack;
                let fits_ground = |q: Vec3| {
                    let (sx, sz) = (q.x - pos.x, q.z - pos.z);
                    let travel = (sx * sx + sz * sz).sqrt();
                    g.floor_after_motion(start, q).0 <= ground_limit + tuning.wall.slide_rise * travel
                };
                let turned_motion = |k: f32| {
                    let out = k * tuning.wall.slide_turn;
                    let scale = 1.0 / (1.0 + out * out);
                    ((tx + nx * out * len) * scale, (tz + nz * out * len) * scale)
                };
                let turned = |k: f32| {
                    let (sx, sz) = turned_motion(k);
                    Vec3::new(pos.x + sx, pos.y, pos.z + sz)
                };
                if fits(slide, 1.0) {
                    pos = slide;
                } else if len > tuning.wall.min_travel && fits_ground(turned(1.0)) {
                    let (mut lo, mut hi) = (0.0f32, 1.0f32);
                    for _ in 0..tuning.wall.bisect[1] {
                        let k = (lo + hi) * 0.5;
                        if fits_ground(turned(k)) {
                            hi = k;
                        } else {
                            lo = k;
                        }
                    }
                    let next = turned(hi);
                    let (sx, sz) = turned_motion(hi);
                    let along = (v.x * tx + v.z * tz) / (len * len);
                    v.x = sx * along;
                    v.z = sz * along;
                    pos = next;
                } else {
                    let (mut lo, mut hi) = (0.0f32, 1.0f32);
                    for _ in 0..tuning.wall.bisect[2] {
                        let t = (lo + hi) * 0.5;
                        let q = Vec3::new(pos.x + tx * t, pos.y, pos.z + tz * t);
                        if fits(q, t) {
                            lo = t;
                        } else {
                            hi = t;
                        }
                    }
                    pos.x += tx * lo;
                    pos.z += tz * lo;
                    if len > tuning.wall.min_travel {
                        let (ux, uz) = (tx / len, tz / len);
                        let along = v.x * ux + v.z * uz;
                        if along > 0.0 {
                            let lost = along * (1.0 - lo);
                            v.x -= ux * lost;
                            v.z -= uz * lost;
                        }
                    }
                }
                (height, grad, tilt_grad) = g.floor_and_tilt_after_motion(transform.position, pos);
            }
        }

        let tilt_grad = if tuning.footprint_tilt >= 0.5 {
            tilt_grad
        } else {
            grad
        };
        let n = floor_normal(grad);
        let rise_now = match ground {
            Some(g) => g.rise_rate(pos),
            None => 0.0,
        };
        let into = v.x * n.x + (v.y - rise_now) * n.y + v.z * n.z;
        if !in_range && pos.y - height <= range {
            hit.fall = (-into).max(0.0);
        }
        if pos.y < height {
            pos.y = height;
            if into < 0.0 {
                if n.y < tuning.slide_normal_y {
                    hit.terrain = hit.terrain.max(-into);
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
            let s = s.clamp(-tuning.lean_component_limit, tuning.lean_component_limit);
            s / (1.0 - s * s).sqrt()
        };
        let thrust_lean =
            slope_of(p.pitch_thrust * throttle * if turbo_on { tuning.turbo_pitch_factor } else { 1.0 });
        let active_pitch = hover.jumping || !in_range || wall_contact;
        let pitch_control = if active_pitch { pilot.aim } else { 0.0 };
        let pitch_weight = pitch_control.abs();
        let pitch_limit = tuning.max_tilt.max(thrust_lean.abs());
        let passive_pitch = (slope_f - thrust_lean).clamp(-pitch_limit, pitch_limit);
        let pitch_target = passive_pitch * (1.0 - pitch_weight) + pitch_control * tuning.air_pitch_limit;
        let moving_turn = if omega > 0.0 && p.veloc_forward > 0.0 {
            (hover.yaw_rate / omega).clamp(-1.0, 1.0) * (speed / p.veloc_forward).min(1.0)
        } else {
            0.0
        };
        let strafe_lean = if tuning.roll_by_velocity >= 0.5 {
            ((v.x * nh_z - v.z * nh_x) / p.veloc_strafe.max(tuning.min_strafe_limit)).clamp(-1.0, 1.0)
        } else {
            pilot.strafe
        };
        let bank_lean = slope_of(p.roll_strafe * strafe_lean + p.roll_steer * moving_turn);
        let roll_limit = tuning.max_tilt.max(bank_lean.abs());
        let roll_target = (slope_r - bank_lean).clamp(-roll_limit, roll_limit);
        let (w, z) = (tuning.tilt_omega, tuning.tilt_zeta);
        let swing = |tilt: &mut f32, rate: &mut f32, target: f32| {
            *rate += (w * w * (target - *tilt) - 2.0 * z * w * *rate) * DT;
            *tilt += *rate * DT;
            if (target - *tilt).abs() < tuning.tilt_position_epsilon && rate.abs() < tuning.tilt_rate_epsilon
            {
                (*tilt, *rate) = (target, 0.0);
            }
            if !(tilt.is_finite() && rate.is_finite()) {
                (*tilt, *rate) = (target, 0.0);
            }
        };
        let untouched = [hover.pitch, hover.roll, hover.pitch_rate, hover.roll_rate] == [0.0; 4];
        if untouched && hover.velocity == Vec3::ZERO {
            hover.pitch = slope_f.clamp(-tuning.max_tilt, tuning.max_tilt);
            hover.roll = slope_r.clamp(-tuning.max_tilt, tuning.max_tilt);
        }
        swing(&mut hover.pitch, &mut hover.pitch_rate, pitch_target);
        swing(&mut hover.roll, &mut hover.roll_rate, roll_target);

        let front = normalize_or(Vec3::new(nh_x, hover.pitch, nh_z), Vec3::new(nh_x, 0.0, nh_z));
        let right_raw = Vec3::new(nh_z, hover.roll, -nh_x);
        let up = normalize_or(cross(front, right_raw), Vec3::new(0.0, 1.0, 0.0));
        let right = cross(up, front);

        let mut v = finite_velocity(v);
        let speed2 = v.x * v.x + v.y * v.y + v.z * v.z;
        if speed2 > tuning.craft_max_speed * tuning.craft_max_speed {
            let scale = tuning.craft_max_speed / speed2.sqrt();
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
}

trait Fixture {
    fn partner_fixture() -> Self;
}
impl Fixture for HoverParams {
    fn partner_fixture() -> Self {
        Self::default()
    }
}

#[test]
fn hover_full_state_matches_reference_for_12000_ticks() {
    let mut rng = rng::Rng::new(0x684f_5652_7374_6570);
    let mut g = ground::Rolling::default();
    let p = HoverParams::partner_fixture();
    let tuning = source::HoverTuning(p);
    let mut current = HoverState::new(HoverClass {
        accel_jump: 4.0,
        pitch_thrust: 0.0625,
        roll_strafe: 0.0625,
        roll_steer: 0.0625,
        ..HoverClass::default()
    });
    current.pose.position.y = 2.0;
    let mut reference = current;
    for tick in 0..12_000u64 {
        g.rise = if tick % 503 < 30 { 2.0 } else { 0.0 };
        let input = HoverInput {
            throttle: (rng.f32() - 0.5) * 2.0,
            strafe: (rng.f32() - 0.5) * 2.0,
            turn: (rng.f32() - 0.5) * 2.0,
            jump: tick % 170 < 10,
            turbo: tick % 601 < 20,
            manual: tick % 800 < 400,
            aim: (rng.f32() - 0.5) * 0.5,
            yaw_command: if tick % 11 < 4 {
                Some((rng.f32() - 0.5) * 2.0)
            } else {
                None
            },
            player: match tick % 3 {
                0 => Some(false),
                1 => Some(true),
                _ => None,
            },
            ..HoverInput::default()
        };
        let got =
            step_hover(&mut current, &input, &g, &p, HoverRules::AxisSpringLaw).expect("valid test data");
        reference.pilot = HoverPilot {
            throttle: input.throttle,
            strafe: input.strafe,
            turn: input.turn,
            jump: input.jump,
            turbo: input.turbo,
            manual: input.manual,
            aim: input.aim,
        };
        let mut pose = reference.pose;
        let hit = source::step_craft_tuned(
            &mut pose,
            &mut reference,
            Some(&source::Ground { query: &g }),
            input.frozen,
            &tuning,
            input.yaw_command,
            input.player,
        );
        reference.pose = pose;
        assert_eq!(
            snapshot(&current, tick).expect("valid test data"),
            snapshot(&reference, tick).expect("valid test data"),
            "state at {tick}"
        );
        assert_eq!(
            [got.hit.fall.to_bits(), got.hit.terrain.to_bits()],
            [hit.fall.to_bits(), hit.terrain.to_bits()],
            "hit at {tick}"
        );
    }
}

#[path = "support/hover_scene.rs"]
mod scene;

#[test]
fn hover_layered_crease_and_wave_streams_match_reference() {
    use regia_phys_core::query::layered::LayeredGround;
    let terrain = scene::terrain();
    let surfaces = scene::surfaces();
    let ground = LayeredGround::new(&terrain, Some(&surfaces), Default::default());
    let mut g = scene::Moving {
        inner: &ground,
        offset: 0.0,
        rise: 0.0,
        wave: [0.0; 2],
    };
    for case in 0..4 {
        let mut rng = rng::Rng::new(0x484f_5645 + case);
        let p = HoverParams {
            universal_drag: if case & 1 != 0 { 1.0 } else { 0.0 },
            air_drag: 0.03125,
            ground_lookahead: if case & 2 != 0 { 0.25 } else { 0.0 },
            slope_thrust: if case & 1 != 0 { 1.0 } else { 0.0 },
            turn_blend_input: if case & 2 != 0 { 1.0 } else { 0.0 },
            roll_by_velocity: if case & 1 != 0 { 1.0 } else { 0.0 },
            wave_push: 0.125,
            throw_rise: 0.25,
            ..HoverParams::partner_fixture()
        };
        let tuning = source::HoverTuning(p);
        let mut current = HoverState::new(HoverClass {
            accel_jump: 8.0,
            pitch_thrust: 0.0625,
            roll_strafe: 0.0625,
            roll_steer: 0.0625,
            ..HoverClass::default()
        });
        current.pose.position = Vec3::new(-8.0, 5.0, -8.0);
        let mut reference = current;
        for tick in 0..12_000u64 {
            let old = g.offset;
            let phase = (tick % 240) as f32;
            g.offset = if phase < 120.0 {
                phase / 120.0
            } else {
                (240.0 - phase) / 120.0
            };
            g.rise = (g.offset - old) / p.dt();
            g.wave = [0.125, -0.0625];
            let input = HoverInput {
                throttle: if tick % 600 < 400 { 1.0 } else { -0.5 },
                strafe: if tick % 1000 < 500 { 0.5 } else { -0.5 },
                turn: (rng.f32() - 0.5) * 0.25,
                jump: tick % 307 < 15,
                manual: true,
                frozen: tick % 997 < 3,
                aim: (rng.f32() - 0.5) * 0.25,
                ..HoverInput::default()
            };
            let got =
                step_hover(&mut current, &input, &g, &p, HoverRules::AxisSpringLaw).expect("valid step");
            reference.pilot = HoverPilot {
                throttle: input.throttle,
                strafe: input.strafe,
                turn: input.turn,
                jump: input.jump,
                turbo: input.turbo,
                manual: input.manual,
                aim: input.aim,
            };
            let mut pose = reference.pose;
            let hit = source::step_craft_tuned(
                &mut pose,
                &mut reference,
                Some(&source::Ground { query: &g }),
                input.frozen,
                &tuning,
                input.yaw_command,
                input.player,
            );
            reference.pose = pose;
            assert_eq!(
                snapshot(&current, tick).expect("snapshot"),
                snapshot(&reference, tick).expect("snapshot"),
                "case {case} tick {tick}"
            );
            assert_eq!(
                [got.hit.fall.to_bits(), got.hit.terrain.to_bits()],
                [hit.fall.to_bits(), hit.terrain.to_bits()]
            );
        }
    }
}

#[test]
fn hover_preserves_signed_zero_pilot_axes_against_reference() {
    use regia_phys_core::hover::HoverGround;
    for query in [&ground::Flat as &dyn HoverGround, &ground::SignedZero] {
        for axis in 0..4 {
            let mut input = HoverInput {
                manual: true,
                ..HoverInput::default()
            };
            match axis {
                0 => input.throttle = -0.0,
                1 => input.strafe = -0.0,
                2 => input.turn = -0.0,
                _ => input.aim = -0.0,
            }
            let p = HoverParams::partner_fixture();
            let mut current = HoverState::default();
            current.pose.position.y = 1.0;
            let mut reference = current;
            step_hover(&mut current, &input, query, &p, HoverRules::AxisSpringLaw).expect("zero axis step");
            reference.pilot = HoverPilot {
                throttle: input.throttle,
                strafe: input.strafe,
                turn: input.turn,
                jump: input.jump,
                turbo: input.turbo,
                manual: input.manual,
                aim: input.aim,
            };
            let mut pose = reference.pose;
            source::step_craft_tuned(
                &mut pose,
                &mut reference,
                Some(&source::Ground { query }),
                false,
                &source::HoverTuning(p),
                None,
                None,
            );
            reference.pose = pose;
            assert_eq!(
                current.pilot.throttle.to_bits(),
                reference.pilot.throttle.to_bits(),
                "throttle sign"
            );
            assert_eq!(
                current.pilot.strafe.to_bits(),
                reference.pilot.strafe.to_bits(),
                "strafe sign"
            );
            assert_eq!(
                current.pilot.turn.to_bits(),
                reference.pilot.turn.to_bits(),
                "turn sign"
            );
            assert_eq!(
                current.pilot.aim.to_bits(),
                reference.pilot.aim.to_bits(),
                "aim sign"
            );
            assert_eq!(
                snapshot(&current, 0).expect("state"),
                snapshot(&reference, 0).expect("state"),
                "axis {axis}"
            );
        }
    }
}
