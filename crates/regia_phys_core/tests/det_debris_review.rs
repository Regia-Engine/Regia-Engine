// SPDX-License-Identifier: MPL-2.0
//! Regression coverage for ballistic boundaries, quantization and hostile debris inputs.

use regia_phys_core::debris::*;
use regia_phys_core::geom::height::GridFrame;
use regia_phys_core::{Material, PinnedLibm, Quaternion, Shape, Vec3, WorldDef};

fn chunk() -> ClosedFormChunk {
    ClosedFormChunk {
        origin: [0.0, 0.5, 0.0],
        velocity: [2.0, -1.0, 0.0],
        orientation: [0.0; 3],
        angular_velocity: [0.0; 3],
        half_height: 0.5,
        seed: 1,
    }
}

#[test]
fn closed_form_no_bounce_advances_remaining_slide() {
    let params = BallisticParams {
        bounce_rule: BounceRule::NoBounce,
        tangential_damping: 1.0,
        rest_speed: 0.1,
        ..BallisticParams::REGIA
    };
    let s = eval_closed_form(&chunk(), 1.0, &params, &FlatFloor::at(0.0), &PinnedLibm);
    assert_eq!(s.position, [2.0, 0.5, 0.0]);
    assert_eq!(s.velocity, [2.0, 0.0, 0.0]);
    assert_eq!(s.bounces, 1);
    assert!(!s.resting);
}

#[test]
fn closed_form_zero_gravity_still_stops_on_hit() {
    let params = BallisticParams {
        gravity: 0.0,
        bounce_rule: BounceRule::StopOnFirstHit,
        ..BallisticParams::REGIA
    };
    let mut c = chunk();
    c.origin[1] = 1.5;
    let s = eval_closed_form(&c, 2.0, &params, &FlatFloor::at(0.0), &PinnedLibm);
    assert_eq!(s.position, [2.0, 0.5, 0.0]);
    assert!(s.resting);
}

#[test]
fn closed_form_overflow_keeps_initial_finite_state() {
    let mut c = chunk();
    c.origin[0] = f32::MAX;
    c.velocity[0] = f32::MAX;
    let params = BallisticParams {
        bounce_rule: BounceRule::NoBounce,
        ..BallisticParams::REGIA
    };
    let sample = eval_closed_form(&c, 2.0, &params, &FlatFloor::at(0.0), &PinnedLibm);
    assert!(sample.position.iter().all(|value| value.is_finite()));
    assert_eq!(sample.position, c.origin);
    assert_eq!(sample.velocity, c.velocity);
}

#[test]
fn closed_form_overflow_refuses_nonfinite_callback_coordinates() {
    struct HighFloor;
    impl DebrisFloor for HighFloor {
        fn floor_at(&self, _pos: Vec3) -> Option<DebrisFloorSample> {
            Some(DebrisFloorSample {
                height: f32::MAX,
                normal: Vec3::Y,
            })
        }

        fn rest_floor(&self, x: f32, z: f32, y_hint: f32, half_height: f32) -> Option<f32> {
            assert!([x, z, y_hint, half_height].iter().all(|value| value.is_finite()));
            Some(f32::MAX)
        }
    }
    let mut c = chunk();
    c.origin[1] = f32::MAX;
    c.half_height = f32::MAX;
    c.velocity[1] = -10.0;
    let params = BallisticParams {
        rest_speed: 0.0,
        ..BallisticParams::REGIA
    };
    let sample = eval_closed_form(&c, 2.0, &params, &HighFloor, &PinnedLibm);
    assert_eq!(sample.position, c.origin);
    assert_eq!(sample.velocity, c.velocity);
}

fn stepped_request(position: Vec3) -> SpawnChunkRequest {
    SpawnChunkRequest {
        position,
        rotation: Quaternion::IDENTITY,
        orientation_rad: [0.0; 3],
        linear_velocity: Vec3::ZERO,
        angular_velocity: Vec3::ZERO,
        lifetime: None,
        kind: ChunkKindSpec::BallisticStepped {
            scalar: PoseScalarKind::F32,
            half_height: 0.5,
        },
    }
}

#[test]
fn closed_form_overflow_keeps_chunk_age_finite() {
    let mut sys = DebrisSystem::new(
        WorldDef::default(),
        DebrisConfig {
            default_lifetime: 0.0,
            ..DebrisConfig::default()
        },
    );
    let mut req = stepped_request(Vec3::new(0.0, 1.0, 0.0));
    req.kind = ChunkKindSpec::BallisticClosedForm {
        half_height: 0.5,
        seed: 1,
    };
    assert!(matches!(
        sys.spawn_chunk(req, &PinnedLibm),
        SpawnOutcome::Spawned(_)
    ));
    sys.step(f32::MAX, &FlatFloor::at(0.0), &PinnedLibm);
    sys.step(f32::MAX, &FlatFloor::at(0.0), &PinnedLibm);
    assert_eq!(sys.chunks()[0].age_s, f32::MAX);
}

#[test]
fn invalid_rigid_spawn_does_not_evict_live_chunk() {
    let mut sys = DebrisSystem::new(
        WorldDef::default(),
        DebrisConfig {
            max_chunks: 1,
            ..DebrisConfig::default()
        },
    );
    let SpawnOutcome::Spawned(id) = sys.spawn_chunk(stepped_request(Vec3::new(0.0, 1.0, 0.0)), &PinnedLibm)
    else {
        panic!("spawn")
    };
    let mut req = stepped_request(Vec3::new(2.0, 1.0, 0.0));
    req.kind = ChunkKindSpec::rigid(Shape::cuboid(0.2, 0.2, 0.2), -1.0, Material::default());
    assert!(matches!(
        sys.spawn_chunk(req, &PinnedLibm),
        SpawnOutcome::InvalidBody(_)
    ));
    assert_eq!(sys.chunks().len(), 1);
    assert_eq!(sys.chunks()[0].id, id);
    assert!(sys.last_removed().is_empty());
}

#[test]
fn dirty_cell_includes_its_shared_boundary() {
    let mut sys = DebrisSystem::new(WorldDef::default(), DebrisConfig::default());
    sys.spawn_chunk(stepped_request(Vec3::new(1.0, 0.5, 0.5)), &PinnedLibm);
    sys.step(1.0 / 60.0, &FlatFloor::at(0.0), &PinnedLibm);
    assert!(matches!(sys.chunks()[0].state, ChunkState::SteppedF32(c) if c.resting));
    assert_eq!(
        sys.notify_dirty_cells(&[DirtyCell { col: 0, row: 0 }], &GridFrame::default()),
        1
    );
}

#[test]
fn fracture_rejects_overflowing_quaternion_norm() {
    let mut pieces = FracturePieces::box_grid(1, 1, 1, [0.5; 3], 1.0);
    pieces.pieces[0].local_rotation = [f32::MAX; 4];
    assert!(pieces.encode().is_err());
}

#[test]
fn quantization_is_idempotent_near_pi_and_at_fine_resolutions() {
    check_quantization(&PinnedLibm);
    check_quantization(&regia_phys_core::PortableTrig);
}

fn check_quantization<M: regia_phys_core::DetMath>(math: &M) {
    for unit in [0.001, 0.1, 1.0, 1.0e-6, 1.0e-8] {
        for axis in [Vec3::X, Vec3::Y, Vec3::Z, Vec3::new(1.0, 2.0, -3.0).normalize()] {
            for angle in [
                0.0,
                1.0e-7,
                0.0005,
                1.0,
                core::f32::consts::PI - 0.0001,
                core::f32::consts::PI,
                core::f32::consts::PI + 0.0001,
            ] {
                let q = Quaternion::from_axis_angle(axis, angle, math);
                let (i, q1) = quantize_quaternion(q, unit, math);
                let (j, q2) = quantize_quaternion(q1, unit, math);
                if unit <= 1.0e-6 {
                    assert!(
                        (q.v.dot(q1.v) + q.s * q1.s).abs() > 0.99999,
                        "provider {}, unit {unit}, angle {angle}, axis {axis:?} lost its orientation",
                        std::any::type_name::<M>()
                    );
                }
                assert_eq!(i, j, "unit {unit}, angle {angle}, axis {axis:?}");
                assert_eq!(q1, q2, "unit {unit}, angle {angle}, axis {axis:?}");
            }
        }
    }
}

#[test]
fn fixed_flight_applies_configured_quadratic_drag() {
    let dt = 1.0 / 60.0;
    let mut c =
        SteppedChunk::<FixedScalar>::from_si([0.0, 10.0, 0.0], [0.0; 3], [5.0, 0.0, 0.0], [0.0; 3], 0.5, dt);
    let params = BallisticParams {
        gravity: 0.0,
        air_density: 1.0,
        quadratic_drag: QuadraticDragParams {
            drag_per_m: 1.0,
            ref_air: 1.0,
            min_speed: 0.0,
        },
        ..BallisticParams::REGIA
    };
    let expected = FixedScalar::vel_from_m_s(
        step_ballistic_velocity(c.velocity_m_s(dt), 0.0, 1.0, params.quadratic_drag, dt),
        dt,
    );
    step_chunk(&mut c, &params, dt, &FlatFloor::at(0.0));
    assert_eq!(c.velocity, expected);
}

#[test]
fn closed_form_handles_tiny_positive_gravity_without_nan() {
    let params = BallisticParams {
        gravity: f32::from_bits(1),
        ..BallisticParams::REGIA
    };
    let mut c = chunk();
    c.origin[1] = 2.0;
    c.velocity[1] = 1.0;
    let s = eval_closed_form(&c, 1.0, &params, &FlatFloor::at(0.0), &PinnedLibm);
    assert!(s.position.iter().all(|v| v.is_finite()));
    assert!(s.velocity.iter().all(|v| v.is_finite()));
}

#[test]
fn invalid_ballistic_spawn_is_rejected_without_recording_nan() {
    let mut sys = DebrisSystem::new(WorldDef::default(), DebrisConfig::default());
    let mut req = stepped_request(Vec3::new(f32::NAN, 1.0, 0.0));
    assert!(matches!(
        sys.spawn_chunk(req.clone(), &PinnedLibm),
        SpawnOutcome::InvalidBody(_)
    ));
    req.position = Vec3::ZERO;
    req.orientation_rad[1] = f32::INFINITY;
    assert!(matches!(
        sys.spawn_chunk(req, &PinnedLibm),
        SpawnOutcome::InvalidBody(_)
    ));
    assert_eq!(sys.active_count(), 0);
}

#[test]
fn stepped_overflow_keeps_the_previous_finite_state() {
    let dt = 1.0 / 60.0;
    let mut c =
        SteppedChunk::<F32Scalar>::from_si([0.0, 1.0, 0.0], [0.0; 3], [f32::MAX; 3], [0.0; 3], 0.5, dt);
    let before = c;
    let params = BallisticParams {
        gravity: 0.0,
        air_density: 0.0,
        ..BallisticParams::REGIA
    };
    step_chunk(&mut c, &params, 4.0, &FlatFloor::at(0.0));
    assert_eq!(c, before);
}

#[test]
fn vector_grid_round_trip_is_stable_at_large_coordinates() {
    for unit in [0.001, 1.0, 1.0e-8, 3.0, 1.0e20, 2.0e38] {
        for v in [
            Vec3::ZERO,
            Vec3::new(f32::MAX, f32::MIN, -0.0),
            Vec3::new(1.0e8, -3.0e7, 16_777_216.0),
            Vec3::new(0.1, -0.1, 1.0),
        ] {
            let (i, f) = quantize_vec3(v, unit);
            assert!(f.is_finite(), "unit {unit}, input {v:?}");
            let (j, g) = quantize_vec3(f, unit);
            assert_eq!(i, j, "unit {unit}, input {v:?}");
            assert_eq!(f, g, "unit {unit}, input {v:?}");
        }
    }
}

#[test]
fn stepped_scalar_platform_bits() {
    use regia_phys_core::hash::Mix;
    let dt = 1.0 / 60.0;
    let params = BallisticParams {
        air_density: 1.2,
        ..BallisticParams::REGIA
    };
    let mut a = SteppedChunk::<F32Scalar>::from_si(
        [0.1, 4.0, -0.5],
        [0.2, -0.3, 0.4],
        [3.0, 2.0, -1.5],
        [0.1, 0.2, -0.3],
        0.1,
        dt,
    );
    let mut b = SteppedChunk::<FixedScalar>::from_si(
        [0.1, 4.0, -0.5],
        [0.2, -0.3, 0.4],
        [3.0, 2.0, -1.5],
        [0.1, 0.2, -0.3],
        0.1,
        dt,
    );
    let mut fm = Mix::new(1);
    let mut im = Mix::new(1);
    for _ in 0..500 {
        step_chunk(&mut a, &params, dt, &FlatFloor::at(0.0));
        step_chunk(&mut b, &params, dt, &FlatFloor::at(0.0));
        for v in [a.position, a.orientation, a.velocity, a.angular_velocity] {
            for c in v {
                fm.u64(u64::from(c.to_bits()));
            }
        }
        fm.u64(u64::from(a.half_height.to_bits()));
        fm.u64(u64::from(a.bounces));
        fm.u64(u64::from(a.resting));
        for v in [b.position, b.orientation, b.velocity, b.angular_velocity] {
            for c in v {
                im.u64(u64::from(c as u32));
            }
        }
        im.u64(u64::from(b.half_height as u32));
        im.u64(u64::from(b.bounces));
        im.u64(u64::from(b.resting));
    }
    assert!(a.resting && b.resting);
    println!(
        "PLATFORM BITS: stepped_f32 {:016x}, stepped_fixed {:016x}",
        fm.finish(),
        im.finish()
    );
}

#[test]
fn dirty_cell_edges_use_the_forward_grid_transform() {
    let frame = GridFrame {
        origin: [0.1, 0.0],
        spacing: 0.3,
        ..GridFrame::default()
    };
    let x = frame.origin[0] + 3.0 * frame.spacing;
    let mut sys = DebrisSystem::new(WorldDef::default(), DebrisConfig::default());
    sys.spawn_chunk(stepped_request(Vec3::new(x, 0.5, 0.15)), &PinnedLibm);
    sys.step(1.0 / 60.0, &FlatFloor::at(0.0), &PinnedLibm);
    assert_eq!(sys.notify_dirty_cells(&[DirtyCell { col: 3, row: 0 }], &frame), 1);
}

#[test]
fn invalid_rigid_material_is_rejected_before_simulation() {
    let mut sys = DebrisSystem::new(WorldDef::default(), DebrisConfig::default());
    let mut req = stepped_request(Vec3::new(0.0, 1.0, 0.0));
    req.kind = ChunkKindSpec::rigid(
        Shape::cuboid(0.2, 0.2, 0.2),
        1.0,
        Material {
            friction: f32::NAN,
            ..Material::default()
        },
    );
    assert!(matches!(
        sys.spawn_chunk(req, &PinnedLibm),
        SpawnOutcome::InvalidBody(_)
    ));
    assert_eq!(sys.world().live_body_count(), 0);
}

#[test]
fn fine_quantization_preserves_orientation_under_seeded_sweep() {
    fine_quantization_sweep(&PinnedLibm);
    fine_quantization_sweep(&regia_phys_core::PortableTrig);
}

fn fine_quantization_sweep<M: regia_phys_core::DetMath>(math: &M) {
    let mut seed = 0x1234_5678_u64;
    let mut draw = || {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        ((seed >> 40) as f32) / 16_777_216.0
    };
    for unit in [1.0e-5, 1.0e-6, 1.0e-8] {
        for _ in 0..400 {
            let axis = Vec3::new(draw() * 2.0 - 1.0, draw() * 2.0 - 1.0, draw() * 2.0 - 1.0).normalize();
            let angle = draw() * core::f32::consts::PI;
            let q = Quaternion::from_axis_angle(axis, angle, math);
            let (i, q1) = quantize_quaternion(q, unit, math);
            let (j, q2) = quantize_quaternion(q1, unit, math);
            assert_eq!(i, j, "unit {unit}, angle {angle}, axis {axis:?}");
            assert_eq!(q1, q2);
            assert!(
                (q.v.dot(q1.v) + q.s * q1.s).abs() > 0.99999,
                "provider {}, unit {unit}, angle {angle}, axis {axis:?} lost its orientation",
                std::any::type_name::<M>()
            );
        }
    }
}
