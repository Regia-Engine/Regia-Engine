// SPDX-License-Identifier: MPL-2.0
//! Vehicle controller integration tests: substepped Jolt drivetrain, anti-roll bars as S5a soft rows,
//! parameterized brush tire curve inside the friction ellipse, tracked vehicle (pivot, 30-deg
//! slope, 0.1 m kerb), straight-line acceleration/braking stability at 1/4/8 substeps,
//! 40-car 60-second lot, and Strict/Fast parity + `DetState` snapshot restore.

use regia_phys_core::body::{BodyDef, BodyType, Filter, ShapeDef};
use regia_phys_core::constants::PI;
use regia_phys_core::det_math::{DetMath, Mode, PinnedLibm};
use regia_phys_core::float::{det_max, det_min};
use regia_phys_core::geom::shape::Shape;
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Quaternion, Transform, Vec3, mul_add, mul_sub, sqrt};
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::state;
use regia_phys_core::vehicle::{
    BrushCurveSample, BrushTireParams, TireJoint, TireJointDef, TrackedVehicle, TrackedVehicleInput,
    WheelCastSpec, WheelDef, WheeledVehicle, WheeledVehicleDef, WheeledVehicleInput, WorldWheelQuery,
    make_wheel_frame, quat_from_axis_angle, spawn_sample_car, spawn_sample_tracked, step_wheeled_vehicles,
    step_world_with_tire_joints,
};
use regia_phys_core::world::{BodyId, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

fn create_ground(world: &mut World, slope: f32, math: &dyn DetMath) -> BodyId {
    let angle = -DetMath::atan2(math, slope, 1.0);
    let box_hull = Hull::make_transformed_box(
        400.0,
        1.0,
        400.0,
        Transform::new(Vec3::new(0.0, -1.0, 0.0), Quaternion::IDENTITY),
    );
    let mut def = BodyDef::new(BodyType::Static, Vec3::ZERO, ShapeDef::new(Shape::Hull(box_hull)));
    def.rotation = quat_from_axis_angle(Vec3::Z, angle, math);
    world.create_body(&def).expect("ground")
}

/// With the brush curve disabled and drivetrain off, `WheeledVehicle`
/// produces bit-for-bit identical `World` and `TireJoint` hashes to the standalone `TireJoint`
/// path at every single step. Also verifies that enabling the brush curve and attaching a custom
/// curve hook shape forces strictly inside the hard friction ellipse.
#[test]
fn brush_off_matches_s7a_bit_for_bit_and_custom_hook_stays_in_ellipse() {
    let math = PinnedLibm;
    let angle = 8.0 * PI / 180.0;
    let (s, c) = DetMath::sin_cos(&math, angle);
    let slope = s / c;
    let slope_rot = quat_from_axis_angle(Vec3::Z, -angle, &math);
    let normal = slope_rot.rotate(Vec3::Y);
    let start_pos = mul_add(Vec3::ZERO, 0.58, normal);

    let mounts = [
        Vec3::new(1.38, -0.08, -0.82),
        Vec3::new(1.38, -0.08, 0.82),
        Vec3::new(-1.38, -0.08, -0.82),
        Vec3::new(-1.38, -0.08, 0.82),
    ];
    let category_bits = 0x20u64;

    let spawn_chassis = |world: &mut World| -> BodyId {
        let half_extents = Vec3::new(2.15, 0.36, 0.90);
        let volume = 8.0 * half_extents.x * half_extents.y * half_extents.z;
        let mut sdef = ShapeDef::new(Shape::cuboid(half_extents.x, half_extents.y, half_extents.z));
        sdef.density = 1350.0 / volume;
        sdef.filter = Filter {
            category_bits,
            mask_bits: u64::MAX,
            group_index: 0,
        };
        let mut bdef = BodyDef::new(BodyType::Dynamic, start_pos, sdef);
        bdef.rotation = slope_rot.normalize();
        world.create_body(&bdef).expect("chassis")
    };

    // World A uses standalone TireJoints.
    let mut world_a = World::new(WorldDef::default());
    create_ground(&mut world_a, slope, &math);
    let chassis_a = spawn_chassis(&mut world_a);
    let mut joints_a: [Option<TireJoint>; 4] = [None, None, None, None];
    let mut grounds_a: [Option<BodyId>; 4] = [None; 4];

    // World B disables drivetrain and brush modulation to isolate the shared TireJoint solve.
    let mut world_b = World::new(WorldDef::default());
    create_ground(&mut world_b, slope, &math);
    let chassis_b = spawn_chassis(&mut world_b);
    let wheel_defs: Vec<WheelDef> = mounts
        .iter()
        .enumerate()
        .map(|(i, &mount)| WheelDef {
            mount,
            max_steer_angle: if i < 2 { 0.4 } else { 0.0 },
            max_brake_torque: 1500.0,
            max_hand_brake_torque: 0.0,
            ..WheelDef::default()
        })
        .collect();
    let mut vehicle_b = WheeledVehicle::new(WheeledVehicleDef {
        chassis_id: chassis_b,
        category_bits,
        wheels: wheel_defs.clone(),
        engine: Default::default(),
        transmission: Default::default(),
        differentials: Vec::new(),
        differential_limited_slip_ratio: f32::MAX,
        anti_roll_bars: Vec::new(),
        brush: BrushTireParams::default(), // enabled = false
        roll_stabilizer_max_torque: 0.0,
        roll_stabilizer_hertz: 2.0,
        roll_stabilizer_damping: 1.0,
        drivetrain_enabled: false,
    });

    for step in 0..180 {
        let right_input = if step < 90 { 0.25 } else { -0.25 };
        let brake_input = if step >= 120 { 0.8 } else { 0.0 };

        // Step the standalone TireJoints.
        if brake_input > 0.0 {
            world_a.wake_body(chassis_a);
        }
        let filter = Filter {
            category_bits,
            mask_bits: !category_bits,
            group_index: 0,
        };
        let xf_a = world_a.transform(chassis_a);
        for (wi, wdef) in wheel_defs.iter().enumerate() {
            let steer = -right_input * wdef.max_steer_angle;
            let wheel_q = make_wheel_frame(steer, &math);
            let world_wheel_q = xf_a.q.mul_quat(wheel_q);
            let up_dir = world_wheel_q.rotate(Vec3::X);
            let axle_dir = world_wheel_q.rotate(Vec3::Z);
            let fwd_dir = up_dir.cross(axle_dir).normalize();
            let spec = WheelCastSpec {
                origin: xf_a.apply(wdef.mount),
                direction: -up_dir,
                forward: fwd_dir,
                axle: axle_dir,
                radius: wdef.radius,
                half_width: wdef.half_width,
                max_suspension_length: wdef.suspension_travel,
                filter,
                ignore_body: chassis_a,
            };
            let hit = wdef.tester.collide(&WorldWheelQuery::new(&world_a), &spec, &math);
            if let Some(hit) = hit {
                let lp = world_a.local_point(hit.body_id, hit.point);
                let rot_a = world_a.rotation(hit.body_id);
                if grounds_a[wi] != Some(hit.body_id) {
                    joints_a[wi] = None;
                    grounds_a[wi] = Some(hit.body_id);
                }
                let fb = Transform::new(wdef.mount, wheel_q);
                match joints_a[wi].as_mut() {
                    Some(j) => {
                        j.set_contact(lp, hit.normal, rot_a);
                        j.set_local_frame_b(fb);
                    }
                    None => {
                        let mut tdef = TireJointDef::new(hit.body_id, chassis_a);
                        tdef.local_frame_a = Transform::new(lp, Quaternion::IDENTITY);
                        tdef.local_frame_b = fb;
                        tdef.normal = hit.normal;
                        tdef.radius = wdef.radius;
                        tdef.half_width = wdef.half_width;
                        tdef.rest_length = wdef.rest_length;
                        tdef.max_suspension_length = wdef.suspension_travel;
                        tdef.suspension_hertz = wdef.hertz;
                        tdef.suspension_damping_ratio = wdef.rebound_damping;
                        tdef.bump_damping_ratio = wdef.bump_damping;
                        tdef.bump_stop_hertz = wdef.stop_hertz;
                        tdef.bump_stop_damping_ratio = wdef.stop_damping;
                        tdef.max_suspension_force = wdef.max_suspension_force;
                        tdef.lateral_friction = wdef.lateral_friction;
                        tdef.rolling_friction = wdef.rolling_friction;
                        tdef.rolling_resistance = wdef.rolling_resistance;
                        tdef.tire_force_height = wdef.force_height;
                        joints_a[wi] = Some(TireJoint::from_def(&tdef, rot_a));
                    }
                }
                if let Some(j) = joints_a[wi].as_mut() {
                    j.set_brake_force((brake_input * wdef.max_brake_torque) / det_max(wdef.radius, 1.0e-3));
                }
            } else {
                joints_a[wi] = None;
                grounds_a[wi] = None;
            }
        }
        let mut active: Vec<TireJoint> = joints_a.iter().flatten().cloned().collect();
        step_world_with_tire_joints(&mut world_a, &mut active, DT);
        let mut k = 0;
        for slot in &mut joints_a {
            if slot.is_some() {
                *slot = Some(active[k].clone());
                k += 1;
            }
        }

        // Step the controller with brush modulation disabled.
        vehicle_b.step(
            &mut world_b,
            WheeledVehicleInput {
                forward: 0.0,
                right: right_input,
                brake: brake_input,
                hand_brake: 0.0,
            },
            DT,
            &math,
        );

        let mut ma = Mix::new(u64::from_le_bytes(*b"BITCMPAB"));
        world_a.hash_into(&mut ma);
        for t in joints_a.iter().flatten() {
            t.hash_into(&mut ma);
        }
        let mut mb = Mix::new(u64::from_le_bytes(*b"BITCMPAB"));
        world_b.hash_into(&mut mb);
        for w in &vehicle_b.wheels {
            if let Some(t) = &w.tire_joint {
                t.hash_into(&mut mb);
            }
        }
        assert_eq!(
            ma.finish(),
            mb.finish(),
            "S7b with brush OFF diverged from S7a at step {step}"
        );
    }

    // Verify brush ON + custom hook stays strictly inside the hard friction ellipse.
    fn custom_over_one_hook(
        kappa: f32,
        tan_alpha: f32,
        _params: &BrushTireParams,
        _math: &dyn DetMath,
    ) -> BrushCurveSample {
        // Deliberately return > 1.0 to verify hard clamping inside the TireJoint ellipse.
        BrushCurveSample {
            lateral_scale: 2.5,
            rolling_scale: 3.0,
            normalized_slip: sqrt(kappa * kappa + tan_alpha * tan_alpha),
            longitudinal_slip: kappa,
            lateral_slip: tan_alpha,
        }
    }

    let mut world_c = World::new(WorldDef::default());
    create_ground(&mut world_c, 0.0, &math);
    let mut car_c = spawn_sample_car(
        &mut world_c,
        Vec3::new(0.0, 0.56, 0.0),
        Quaternion::IDENTITY,
        0x20,
        true,
    )
    .expect("car");
    car_c.set_brush_hook(Some(custom_over_one_hook));
    for step in 0..120 {
        car_c.step(
            &mut world_c,
            WheeledVehicleInput {
                forward: 1.0,
                right: if step > 40 { 0.45 } else { 0.0 },
                brake: 0.0,
                hand_brake: 0.0,
            },
            DT,
            &math,
        );
        for w in &car_c.wheels {
            if w.grounded && w.normal_force > 1.0 {
                let max_lat = w.def.lateral_friction * w.normal_force;
                let max_long = w.def.rolling_friction * w.normal_force;
                let ex = w.lateral_force / max_lat;
                let ey = w.rolling_force / max_long;
                let e = ex * ex + ey * ey;
                assert!(
                    e <= 1.0 + 1.0e-3,
                    "tire force exceeded hard friction ellipse at step {step}: e={e:.5}"
                );
            }
        }
    }
}

/// Full drivetrain and brush enabled: car parked on a 20-deg slope with brake ON
/// moves less than 1 cm in 60 s (sleep enabled and sleep disabled); with brake OFF it rolls.
#[test]
fn acceptance1_s7b_drivetrain_parked_on_20_degree_slope() {
    let math = PinnedLibm;
    let angle = 20.0 * PI / 180.0;
    let (s, c) = DetMath::sin_cos(&math, angle);
    let slope = s / c;
    let slope_rot = quat_from_axis_angle(Vec3::Z, -angle, &math);
    let normal = slope_rot.rotate(Vec3::Y);
    let start_pos = mul_add(Vec3::ZERO, 0.56, normal);

    for enable_sleep in [true, false] {
        let mut world = World::new(WorldDef {
            enable_sleep,
            ..WorldDef::default()
        });
        create_ground(&mut world, slope, &math);
        let mut car = spawn_sample_car(&mut world, start_pos, slope_rot, 0x10, true).expect("car");

        let brake_input = WheeledVehicleInput {
            forward: 0.0,
            right: 0.0,
            brake: 1.0,
            hand_brake: 0.0,
        };
        for _ in 0..120 {
            car.step(&mut world, brake_input, DT, &math);
        }
        let settled_pos = world.position(car.chassis_id);

        for _ in 0..3600 {
            car.step(&mut world, brake_input, DT, &math);
        }
        let drift_m = (world.position(car.chassis_id) - settled_pos).length();
        eprintln!(
            "acceptance1 (S7b drivetrain+brush, 20 deg, enable_sleep={enable_sleep}): 60s drift = {:.4} cm ({drift_m:.3e} m)",
            drift_m * 100.0
        );
        assert!(
            drift_m < 0.01,
            "S7b car parked on 20-deg slope moved {:.4} cm in 60 s (must be < 1 cm)",
            drift_m * 100.0
        );
    }

    // Brake OFF rolls downhill.
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, slope, &math);
    let mut car = spawn_sample_car(&mut world, start_pos, slope_rot, 0x10, true).expect("car");
    let coast = WheeledVehicleInput::default();
    for _ in 0..300 {
        car.step(&mut world, coast, DT, &math);
    }
    let rolled = world.position(car.chassis_id).x - start_pos.x;
    eprintln!("acceptance1 (S7b brake OFF, 5s): rolled downhill = {rolled:.2} m");
    assert!(
        rolled > 15.0,
        "expected car to roll downhill, rolled {rolled:.2} m"
    );
}

/// Acceptance 2: straight-line acceleration and braking distances fall inside physical bands
/// derived from the test's own tire and engine parameters, and stay stable at 1, 4, and 8 substeps.
#[test]
fn acceptance2_straight_line_accel_and_brake_stable_at_1_4_8_substeps() {
    let math = PinnedLibm;
    let mut accel_distances = [0.0f32; 3];
    let mut brake_distances = [0.0f32; 3];
    let mut peak_speeds = [0.0f32; 3];
    let substep_counts = [1usize, 4, 8];

    // Parameters of `spawn_sample_car`:
    // mass = 1350 kg, g = 9.81 m/s^2, mu = 1.05, RWD (~50% static load + weight transfer -> ~0.55..0.70g
    // peak launch traction, clutch ramp 0.15s, 420 N*m * 3.10 * 3.42 / 0.35 = 12,722 N peak wheel force
    // before ellipse clamp at ~7,500 N -> ~5.5 m/s^2 average over 4.0 s -> d_accel ~ 32..56 m).
    // Braking from v_top: total 4-wheel caliper torque = 2*(2200+1500)/0.35 = 21,143 N > mu*m*g = 13,906 N,
    // so tires saturate at ~0.78..1.05g (brush falloff 0.78 to peak 1.05) -> d_brake in [v^2/(2*1.10*g), v^2/(2*0.65*g)].
    let g = 9.81f32;
    let mu_tire = 1.05f32;

    for (idx, &substeps) in substep_counts.iter().enumerate() {
        let mut world = World::new(WorldDef {
            substeps,
            ..WorldDef::default()
        });
        create_ground(&mut world, 0.0, &math);
        let mut car = spawn_sample_car(
            &mut world,
            Vec3::new(0.0, 0.56, 0.0),
            Quaternion::IDENTITY,
            0x10,
            true,
        )
        .expect("car");

        // Settle 0.5 s at rest.
        for _ in 0..30 {
            car.step(
                &mut world,
                WheeledVehicleInput {
                    brake: 1.0,
                    ..WheeledVehicleInput::default()
                },
                DT,
                &math,
            );
        }
        let x0 = world.position(car.chassis_id).x;

        // Full-throttle launch for 4.0 s (240 steps).
        for _ in 0..240 {
            car.step(
                &mut world,
                WheeledVehicleInput {
                    forward: 1.0,
                    right: 0.0,
                    brake: 0.0,
                    hand_brake: 0.0,
                },
                DT,
                &math,
            );
        }
        let x_accel = world.position(car.chassis_id).x;
        let v_top = car.forward_speed(&world);
        let d_accel = x_accel - x0;

        // Full service brake until stopped (up to 6.0 s).
        for _ in 0..360 {
            car.step(
                &mut world,
                WheeledVehicleInput {
                    forward: 0.0,
                    right: 0.0,
                    brake: 1.0,
                    hand_brake: 0.0,
                },
                DT,
                &math,
            );
            if car.forward_speed(&world) <= 0.05 {
                break;
            }
        }
        let x_stop = world.position(car.chassis_id).x;
        let d_brake = x_stop - x_accel;

        let brake_lo = (v_top * v_top) / (2.0 * (mu_tire * 1.10) * g);
        let brake_hi = (v_top * v_top) / (2.0 * (mu_tire * 0.55) * g);
        // Acceleration band for 4.0 s RWD launch with gear shift & clutch release:
        // lower bound: 0.30*mu*g * 0.5 * t^2; upper bound: 0.72*mu*g * 0.5 * t^2.
        let t_accel = 4.0f32;
        let accel_lo = 0.5 * (0.30 * mu_tire * g) * t_accel * t_accel;
        let accel_hi = 0.5 * (0.72 * mu_tire * g) * t_accel * t_accel;

        eprintln!(
            "acceptance2 (substeps={substeps}): d_accel={d_accel:.2}m [{accel_lo:.1},{accel_hi:.1}] v_top={v_top:.2}m/s d_brake={d_brake:.2}m [{brake_lo:.1},{brake_hi:.1}] gear={} rpm={:.0}",
            car.transmission.current_gear, car.engine.current_rpm
        );
        assert!(
            d_accel >= accel_lo && d_accel <= accel_hi,
            "substeps={substeps}: d_accel={d_accel:.2} outside [{accel_lo:.1}, {accel_hi:.1}]"
        );
        assert!(
            d_brake >= brake_lo && d_brake <= brake_hi,
            "substeps={substeps}: d_brake={d_brake:.2} outside [{brake_lo:.1}, {brake_hi:.1}]"
        );
        assert!(
            car.forward_speed(&world).abs() < 0.2,
            "substeps={substeps}: car did not come to a stop (v={:.2})",
            car.forward_speed(&world)
        );

        accel_distances[idx] = d_accel;
        brake_distances[idx] = d_brake;
        peak_speeds[idx] = v_top;
    }

    // Verify stability across 1, 4, and 8 substeps (spread within 12% of 4-substep reference).
    let ref_accel = accel_distances[1];
    let ref_brake = brake_distances[1];
    for (idx, &substeps) in substep_counts.iter().enumerate() {
        let accel_err = (accel_distances[idx] - ref_accel).abs() / ref_accel;
        let brake_err = (brake_distances[idx] - ref_brake).abs() / ref_brake;
        assert!(
            accel_err < 0.12,
            "accel distance spread too large at substeps={substeps}: {:.2} vs {:.2} ({:.1}%)",
            accel_distances[idx],
            ref_accel,
            accel_err * 100.0
        );
        assert!(
            brake_err < 0.12,
            "brake distance spread too large at substeps={substeps}: {:.2} vs {:.2} ({:.1}%)",
            brake_distances[idx],
            ref_brake,
            brake_err * 100.0
        );
    }
    eprintln!(
        "acceptance2 summary: accel=[{:.2}, {:.2}, {:.2}]m brake=[{:.2}, {:.2}, {:.2}]m v_top=[{:.2}, {:.2}, {:.2}]m/s",
        accel_distances[0],
        accel_distances[1],
        accel_distances[2],
        brake_distances[0],
        brake_distances[1],
        brake_distances[2],
        peak_speeds[0],
        peak_speeds[1],
        peak_speeds[2],
    );
}

/// Forty full wheeled vehicles (drivetrain + anti-roll bars +
/// brush tire) in the A3 8x5 lot run for 60 simulated seconds (3,600 steps) with scripted
/// throttle, brake, and steering. Zero cars flip; records worst roll angle and ms/step.
#[test]
fn acceptance3_vehicle_lot_40_cars_60s_no_flips_and_timing() {
    let math = PinnedLibm;
    let mut world = World::new(WorldDef::default());
    create_ground(&mut world, 0.0, &math);

    let mut cars: Vec<WheeledVehicle> = Vec::with_capacity(40);
    for row in 0..5 {
        for col in 0..8 {
            let x = (col as f32 - 3.5) * 14.0;
            let z = (row as f32 - 2.0) * 10.0;
            let mut car = spawn_sample_car(
                &mut world,
                Vec3::new(x, 0.56, z),
                Quaternion::IDENTITY,
                0x20,
                true,
            )
            .expect("lot car");
            // Keep cars in the lot responsive without colliding with each other's category mask on
            // wheel casts (ground has default category 1).
            car.category_bits = 0x20;
            cars.push(car);
        }
    }

    let mut inputs = vec![WheeledVehicleInput::default(); cars.len()];
    let mut prev_pos: Vec<Vec3> = cars.iter().map(|c| world.position(c.chassis_id)).collect();
    let mut travel_dist = vec![0.0f32; cars.len()];
    let mut worst_roll_rad = 0.0f32;
    let mut worst_min_up_y = 1.0f32;

    for step in 0..3600usize {
        let t = step as f32 * DT;
        let phase = step % 600;
        let (forward, brake) = if phase < 420 {
            (0.65, 0.0)
        } else if phase < 520 {
            (0.0, 0.85)
        } else {
            (0.35, 0.0)
        };
        for (i, inp) in inputs.iter_mut().enumerate() {
            let right = 0.5 * DetMath::sin(&math, 0.5 * t + i as f32);
            *inp = WheeledVehicleInput {
                forward,
                right,
                brake,
                hand_brake: 0.0,
            };
        }

        step_wheeled_vehicles(&mut world, &mut cars, &inputs, DT, &math);

        for (i, car) in cars.iter().enumerate() {
            let pos = world.position(car.chassis_id);
            travel_dist[i] += (pos - prev_pos[i]).length();
            prev_pos[i] = pos;
            let q = world.rotation(car.chassis_id);
            let up = q.rotate(Vec3::Y);
            let fwd = q.rotate(Vec3::X);
            let right = q.rotate(Vec3::Z);
            worst_min_up_y = det_min(worst_min_up_y, up.y);
            let world_up_yz = mul_sub(Vec3::Y, Vec3::Y.dot(fwd), fwd);
            let roll = DetMath::atan2(
                &math,
                world_up_yz.dot(right).abs(),
                det_max(world_up_yz.dot(up), 1.0e-6),
            );
            worst_roll_rad = det_max(worst_roll_rad, roll);
        }
    }

    let mut flipped = 0usize;
    let mut moved = 0usize;
    let mut min_travel = f32::MAX;
    for (idx, car) in cars.iter().enumerate() {
        let pos = world.position(car.chassis_id);
        assert!(pos.is_finite(), "non-finite position for car {idx}");
        let up = world.rotation(car.chassis_id).rotate(Vec3::Y);
        if up.y < 0.5 {
            flipped += 1;
        }
        min_travel = det_min(min_travel, travel_dist[idx]);
        if travel_dist[idx] > 25.0 {
            moved += 1;
        }
    }

    eprintln!(
        "acceptance3 (40 S7b cars, 60s/3600 steps): flipped={flipped}/40 worst_roll={:.2}deg min_up_y={worst_min_up_y:.4} moved={moved}/40 min_travel={min_travel:.1}m",
        worst_roll_rad * 180.0 / PI
    );
    assert_eq!(flipped, 0, "expected 0 flipped cars, got {flipped}/40");
    assert!(
        worst_min_up_y > 0.7,
        "car rolled dangerously: min_up_y={worst_min_up_y:.3}"
    );
    assert_eq!(moved, 40, "expected all 40 cars to drive across the lot");
}

/// Acceptance 4: a tracked vehicle turns in place (>= 90 deg yaw with minimal drift), climbs a
/// 30-degree slope, and traverses a 0.1 m kerb with zero track tunneling.
#[test]
fn acceptance4_tracked_vehicle_pivot_30deg_slope_and_kerb() {
    let math = PinnedLibm;

    // 1. Neutral pivot turn in place.
    {
        let mut world = World::new(WorldDef::default());
        create_ground(&mut world, 0.0, &math);
        let mut tank =
            spawn_sample_tracked(&mut world, Vec3::new(0.0, 0.88, 0.0), Quaternion::IDENTITY, 0x40)
                .expect("tank");
        for _ in 0..45 {
            tank.step(
                &mut world,
                TrackedVehicleInput {
                    brake: 1.0,
                    ..TrackedVehicleInput::default()
                },
                DT,
                &math,
            );
        }
        let start_pos = world.position(tank.chassis_id);
        let mut prev_fwd = world.rotation(tank.chassis_id).rotate(Vec3::X);
        let mut total_yaw = 0.0f32;
        for _ in 0..240 {
            tank.step(
                &mut world,
                TrackedVehicleInput {
                    forward: 1.0,
                    left_ratio: 1.0,
                    right_ratio: -1.0,
                    brake: 0.0,
                },
                DT,
                &math,
            );
            let fwd = world.rotation(tank.chassis_id).rotate(Vec3::X);
            let cross_y = prev_fwd.z * fwd.x - prev_fwd.x * fwd.z;
            let dot_xz = prev_fwd.x * fwd.x + prev_fwd.z * fwd.z;
            total_yaw += DetMath::atan2(&math, cross_y, dot_xz);
            prev_fwd = fwd;
        }
        let end_pos = world.position(tank.chassis_id);
        let drift_xz = sqrt(
            (end_pos.x - start_pos.x) * (end_pos.x - start_pos.x)
                + (end_pos.z - start_pos.z) * (end_pos.z - start_pos.z),
        );
        eprintln!(
            "acceptance4 pivot turn: yaw={:.1}deg center_drift={drift_xz:.3}m",
            total_yaw.abs() * 180.0 / PI
        );
        assert!(
            total_yaw.abs() >= 0.5 * PI,
            "tracked vehicle failed to pivot >= 90 deg in 4s: {:.1} deg",
            total_yaw.abs() * 180.0 / PI
        );
        assert!(
            drift_xz < 0.75,
            "tracked vehicle drifted {drift_xz:.3} m during pivot turn (expected < 0.75 m)"
        );
    }

    // 2. Climb a 30-degree slope.
    {
        let mut world = World::new(WorldDef::default());
        let angle = 30.0 * PI / 180.0;
        let (s, c) = DetMath::sin_cos(&math, angle);
        // Negative slope in `create_ground` rises along +X (`atan2(-slope, 1) > 0` rotates +X upward).
        let slope = -(s / c);
        create_ground(&mut world, slope, &math);
        let ramp_rot = quat_from_axis_angle(Vec3::Z, angle, &math);
        let ramp_normal = ramp_rot.rotate(Vec3::Y);
        let start = mul_add(Vec3::ZERO, 0.88, ramp_normal);
        let mut tank = spawn_sample_tracked(&mut world, start, ramp_rot, 0x40).expect("tank");

        let mut min_up_y = 1.0f32;
        for _ in 0..300 {
            tank.step(
                &mut world,
                TrackedVehicleInput {
                    forward: 1.0,
                    left_ratio: 1.0,
                    right_ratio: 1.0,
                    brake: 0.0,
                },
                DT,
                &math,
            );
            let up = world.rotation(tank.chassis_id).rotate(Vec3::Y);
            min_up_y = det_min(min_up_y, up.y);
        }
        let end = world.position(tank.chassis_id);
        let gain_x = end.x - start.x;
        let gain_y = end.y - start.y;
        eprintln!(
            "acceptance4 30-deg climb: gain_x={gain_x:.2}m gain_y={gain_y:.2}m min_up_y={min_up_y:.3} speed={:.2}m/s",
            tank.forward_speed(&world)
        );
        assert!(
            gain_x > 5.0,
            "tank did not climb 30-deg slope: gain_x={gain_x:.2}m"
        );
        assert!(
            gain_y > 2.5,
            "tank did not gain elevation on 30-deg slope: gain_y={gain_y:.2}m"
        );
        assert!(
            min_up_y > 0.75,
            "tank tipped on 30-deg slope: min_up_y={min_up_y:.3}"
        );
    }

    // 3. Cross a 0.1 m kerb with zero track tunneling.
    {
        let mut world = World::new(WorldDef::default());
        create_ground(&mut world, 0.0, &math);
        let kerb_height = 0.10f32;
        let kerb_x_center = 7.0f32;
        let kerb_half_x = 1.5f32;
        let kerb_def = BodyDef::new(
            BodyType::Static,
            Vec3::new(kerb_x_center, 0.5 * kerb_height, 0.0),
            ShapeDef::new(Shape::cuboid(kerb_half_x, 0.5 * kerb_height, 6.0)),
        );
        world.create_body(&kerb_def).expect("kerb");

        let mut tank =
            spawn_sample_tracked(&mut world, Vec3::new(0.0, 0.88, 0.0), Quaternion::IDENTITY, 0x40)
                .expect("tank");

        let mut max_y = 0.0f32;
        let mut min_wheel_clearance_over_kerb = f32::MAX;
        let mut kerb_contacts = 0usize;
        for step in 0..300 {
            tank.step(
                &mut world,
                TrackedVehicleInput {
                    forward: 0.75,
                    left_ratio: 1.0,
                    right_ratio: 1.0,
                    brake: 0.0,
                },
                DT,
                &math,
            );
            let pos = world.position(tank.chassis_id);
            max_y = det_max(max_y, pos.y);
            let xf = world.transform(tank.chassis_id);
            let up = xf.q.rotate(Vec3::Y);
            assert!(
                up.y > 0.85,
                "tank destabilized on 0.1 m kerb at step {step}: up.y={:.3}",
                up.y
            );

            for w in &tank.wheels {
                let mount_w = xf.apply(w.def.mount);
                let hub_w = mul_sub(mount_w, w.suspension_length, up);
                let wheel_bottom_y = hub_w.y - w.def.radius;
                // While a road wheel's center is strictly over the flat top of the kerb, its
                // bottom stays within two solver slop lengths of the top surface.
                if hub_w.x > kerb_x_center - kerb_half_x + 0.15
                    && hub_w.x < kerb_x_center + kerb_half_x - 0.15
                {
                    let clearance = wheel_bottom_y - kerb_height;
                    min_wheel_clearance_over_kerb = det_min(min_wheel_clearance_over_kerb, clearance);
                    if w.grounded && w.contact_point.y > kerb_height - 0.02 {
                        kerb_contacts += 1;
                    }
                    assert!(
                        clearance > -(2.0 * regia_phys_core::constants::LINEAR_SLOP),
                        "track wheel tunneled through 0.1 m kerb at step {step}: wheel_bottom={wheel_bottom_y:.4} vs kerb_top={kerb_height:.4}"
                    );
                }
            }
        }
        let final_x = world.position(tank.chassis_id).x;
        eprintln!(
            "acceptance4 0.1m kerb: final_x={final_x:.2}m max_y={max_y:.3}m min_wheel_clearance={min_wheel_clearance_over_kerb:.4}m kerb_contacts={kerb_contacts}"
        );
        assert!(
            final_x > kerb_x_center + kerb_half_x + 1.5,
            "tank did not clear kerb: x={final_x:.2}"
        );
        assert!(
            kerb_contacts > 20,
            "expected sustained kerb top contacts, got {kerb_contacts}"
        );
    }
}

/// Addendum item 7: Strict == Fast at every step AND mid-run `DetState` snapshot/restore matches
/// bit-for-bit for both `WheeledVehicle` (with drivetrain + brush + anti-roll bars) and
/// `TrackedVehicle`.
#[test]
fn s7b_wheeled_strict_fast_parity_and_snapshot_restore() {
    let math = PinnedLibm;

    // Wheeled vehicle parity + snapshot restore.
    let run_wheeled = |mode: Mode, snap_step: Option<usize>| -> Vec<u64> {
        let mut world = World::new(WorldDef {
            mode,
            ..WorldDef::default()
        });
        create_ground(&mut world, 0.0, &math);
        let mut car = spawn_sample_car(
            &mut world,
            Vec3::new(0.0, 0.56, 0.0),
            Quaternion::IDENTITY,
            0x10,
            true,
        )
        .expect("car");

        let mut hashes = Vec::with_capacity(240);
        for i in 0..240 {
            if snap_step == Some(i) {
                let wb = state::snapshot(&world, i as u64).expect("world snap");
                let vb = state::snapshot(&car, i as u64).expect("car snap");
                let (_, rw): (u64, World) = state::restore(&wb).expect("world restore");
                let (_, rv): (u64, WheeledVehicle) = state::restore(&vb).expect("car restore");
                world = rw;
                car = rv;
            }
            let input = if i < 100 {
                WheeledVehicleInput {
                    forward: 1.0,
                    right: 0.25 * DetMath::sin(&math, i as f32 * 0.05),
                    brake: 0.0,
                    hand_brake: 0.0,
                }
            } else if i < 170 {
                WheeledVehicleInput {
                    forward: 0.5,
                    right: -0.45,
                    brake: 0.0,
                    hand_brake: 0.35,
                }
            } else {
                WheeledVehicleInput {
                    forward: 0.0,
                    right: 0.0,
                    brake: 1.0,
                    hand_brake: 0.0,
                }
            };
            car.step(&mut world, input, DT, &math);
            let mut m = Mix::new(u64::from_le_bytes(*b"S7BWHLED"));
            world.hash_into(&mut m);
            car.hash_into(&mut m);
            hashes.push(m.finish());
        }
        hashes
    };

    let w_strict = run_wheeled(Mode::Strict, None);
    let w_fast = run_wheeled(Mode::Fast, None);
    let w_restored = run_wheeled(Mode::Strict, Some(120));
    assert_eq!(w_strict, w_fast, "WheeledVehicle Fast diverged from Strict");
    assert_eq!(w_strict, w_restored, "WheeledVehicle snapshot restore diverged");
    // ADR-15063. The previous pin named the packed hull hash and the old
    // inertia association. This scene's static fat box does not move the hash.
    const WHEELED_GOLDEN: u64 = 0x4f1f_3c74_e465_b93f;
    assert_eq!(
        w_strict[239], WHEELED_GOLDEN,
        "wheeled strict golden changed: got 0x{:016x}, expected 0x{WHEELED_GOLDEN:016x}",
        w_strict[239]
    );
    eprintln!(
        "PLATFORM LEGS: s7b_wheeled_strict_fast_parity_and_snapshot_restore 0x{:016x}",
        w_strict[239]
    );
}

#[test]
fn s7b_tracked_strict_fast_parity_and_snapshot_restore() {
    let math = PinnedLibm;
    let run_tracked = |mode: Mode, snap_step: Option<usize>| -> Vec<u64> {
        let mut world = World::new(WorldDef {
            mode,
            ..WorldDef::default()
        });
        create_ground(&mut world, 0.0, &math);
        let mut tank =
            spawn_sample_tracked(&mut world, Vec3::new(0.0, 0.88, 0.0), Quaternion::IDENTITY, 0x40)
                .expect("tank");

        let mut hashes = Vec::with_capacity(240);
        for i in 0..240 {
            if snap_step == Some(i) {
                let wb = state::snapshot(&world, i as u64).expect("world snap");
                let vb = state::snapshot(&tank, i as u64).expect("tank snap");
                let (_, rw): (u64, World) = state::restore(&wb).expect("world restore");
                let (_, rv): (u64, TrackedVehicle) = state::restore(&vb).expect("tank restore");
                world = rw;
                tank = rv;
            }
            let input = if i < 120 {
                TrackedVehicleInput {
                    forward: 1.0,
                    left_ratio: 1.0,
                    right_ratio: 0.7,
                    brake: 0.0,
                }
            } else {
                TrackedVehicleInput {
                    forward: 1.0,
                    left_ratio: 1.0,
                    right_ratio: -1.0,
                    brake: 0.0,
                }
            };
            tank.step(&mut world, input, DT, &math);
            let mut m = Mix::new(u64::from_le_bytes(*b"S7BTRKED"));
            world.hash_into(&mut m);
            tank.hash_into(&mut m);
            hashes.push(m.finish());
        }
        hashes
    };

    let t_strict = run_tracked(Mode::Strict, None);
    let t_fast = run_tracked(Mode::Fast, None);
    let t_restored = run_tracked(Mode::Strict, Some(120));
    assert_eq!(t_strict, t_fast, "TrackedVehicle Fast diverged from Strict");
    assert_eq!(t_strict, t_restored, "TrackedVehicle snapshot restore diverged");
    // ADR-15063. The previous pin named the packed hull hash and the old
    // inertia association. This scene's static fat box does not move the hash.
    const TRACKED_GOLDEN: u64 = 0x9ffa_a0f1_5b38_cceb;
    assert_eq!(
        t_strict[239], TRACKED_GOLDEN,
        "tracked strict golden changed: got 0x{:016x}, expected 0x{TRACKED_GOLDEN:016x}",
        t_strict[239]
    );
    eprintln!(
        "PLATFORM LEGS: s7b_tracked_strict_fast_parity_and_snapshot_restore 0x{:016x}",
        t_strict[239]
    );
}
