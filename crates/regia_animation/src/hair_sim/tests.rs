// SPDX-License-Identifier: MPL-2.0
//! Behavior of the guide simulator: equilibrium, response, determinism, seek and refusals.

use super::*;

const DT: f32 = 1.0 / 60.0;

/// Two guides of nine points, 0.4 m long: one hangs, one arches sideways first.
fn sim(params: HairSimParams) -> HairGuideSim {
    let mut rest = Vec::new();
    for i in 0..9 {
        rest.push(Vec3::new(0.0, -0.05 * i as f32, 0.0));
    }
    for i in 0..9 {
        let t = i as f32 / 8.0;
        rest.push(Vec3::new(0.1 + 0.15 * t, 0.05 * t - 0.35 * t * t, 0.02 * t));
    }
    HairGuideSim::from_guides(&rest, &[0, 9, 18], params).expect("valid guides")
}

fn at(root: Affine3A) -> HairStepInput<'static> {
    HairStepInput {
        root,
        ..Default::default()
    }
}

fn bits(points: &[Vec3]) -> Vec<[u32; 3]> {
    points.iter().map(|p| p.to_array().map(f32::to_bits)).collect()
}

/// A moving, turning head with gusts; every value comes from the step number.
fn scripted(step: u64) -> HairStepInput<'static> {
    let t = step as f32 * DT;
    let sway = t * (2.0 - t) * 0.5;
    HairStepInput {
        root: Affine3A::from_rotation_translation(
            Quat::from_xyzw(0.1 * sway, 0.3 * sway, 0.0, 1.0).normalize(),
            Vec3::new(sway, 1.7, 0.4 * t),
        ),
        wind: Vec3::new(if step % 40 < 20 { 6.0 } else { 1.0 }, 0.0, 2.0),
        colliders: &[],
    }
}

#[test]
fn an_upright_groom_at_rest_does_not_move() {
    let mut hair = sim(HairSimParams::default());
    for _ in 0..600 {
        hair.step(DT, &at(Affine3A::from_translation(Vec3::new(3.0, 1.7, -8.0))))
            .expect("step");
    }
    assert_eq!(hair.steps(), 600);
    assert!(hair.max_deflection() < 1.0e-4, "drift {}", hair.max_deflection());
}

#[test]
fn a_tilted_head_lets_the_hair_fall() {
    let mut hair = sim(HairSimParams {
        stiffness: 0.02,
        tip_stiffness: 0.005,
        ..Default::default()
    });
    let quarter = Affine3A::from_quat(Quat::from_rotation_z(core::f32::consts::FRAC_PI_2));
    for _ in 0..240 {
        hair.step(DT, &at(quarter)).expect("step");
    }
    let tip = hair.world_positions()[8];
    let stiff_tip = quarter.transform_point3(Vec3::new(0.0, -0.4, 0.0));
    assert!(stiff_tip.y.abs() < 1.0e-5);
    assert!(tip.y < -0.1, "the hanging guide falls toward the ground: {tip}");
}

#[test]
fn segments_keep_their_length_and_roots_stay_on_the_scalp() {
    let mut hair = sim(HairSimParams::default());
    let rest = hair.local_positions();
    for step in 0..200 {
        hair.step(DT, &scripted(step)).expect("step");
    }
    assert!(hair.max_deflection() > 0.01, "the script moves the hair");
    let now = hair.local_positions();
    for guide in [0..9usize, 9..18] {
        assert_eq!(now[guide.start], rest[guide.start]);
        for i in guide.start + 1..guide.end {
            let (a, b) = (now[i].distance(now[i - 1]), rest[i].distance(rest[i - 1]));
            assert!((a - b).abs() < 1.0e-4, "segment {i}: {a} against {b}");
        }
    }
}

#[test]
fn wind_bends_hair_downwind_and_more_at_the_tip() {
    let mut hair = sim(HairSimParams::default());
    let input = HairStepInput {
        wind: Vec3::new(0.0, 0.0, 8.0),
        ..Default::default()
    };
    for _ in 0..300 {
        hair.step(DT, &input).expect("step");
    }
    let p = hair.local_positions();
    assert!(p[8].z > 0.02, "tip {}", p[8]);
    assert!(p[8].z > p[4].z && p[4].z > p[1].z);

    let mut sheltered = sim(HairSimParams {
        air_drag: 0.0,
        ..Default::default()
    });
    for _ in 0..300 {
        sheltered.step(DT, &input).expect("step");
    }
    assert!(sheltered.max_deflection() < 1.0e-4);
}

#[test]
fn steady_motion_adds_no_force_but_the_airstream_does() {
    let run = |air_drag, frame: f32| {
        let mut hair = sim(HairSimParams {
            air_drag,
            ..Default::default()
        });
        let mut x = 0.0f32;
        // The start is a jolt; let it settle.
        for _ in 0..(12.0 / frame) as u32 {
            hair.step(frame, &at(Affine3A::from_translation(Vec3::new(x, 0.0, 0.0))))
                .expect("step");
            x += 10.0 * frame;
        }
        hair.local_positions()[8].x
    };
    assert!(run(0.0, DT).abs() < 1.0e-3);
    assert!(
        run(0.0, 1.0 / 144.0).abs() < 2.0e-3,
        "a frame rate above the step rate must not shake the hair"
    );
    assert!(run(1.0, DT) < -0.02, "hair trails behind a moving head");
}

#[test]
fn a_jolt_swings_the_hair_back_and_it_settles() {
    let mut hair = sim(HairSimParams {
        air_drag: 0.0,
        ..Default::default()
    });
    hair.step(DT, &at(Affine3A::IDENTITY)).expect("step");
    let moved = at(Affine3A::from_translation(Vec3::new(0.2, 0.0, 0.0)));
    for _ in 0..3 {
        hair.step(DT, &moved).expect("step");
    }
    assert!(
        hair.local_positions()[8].x < -0.02,
        "inertia keeps the tip behind"
    );
    for _ in 0..1200 {
        hair.step(DT, &moved).expect("step");
    }
    assert!(hair.max_deflection() < 1.0e-3);
}

#[test]
fn colliders_keep_points_outside() {
    for shape in [
        ColliderShape::Sphere { radius: 0.1 },
        ColliderShape::Capsule {
            radius: 0.1,
            tail: Vec3::new(0.0, 0.0, 0.3),
        },
    ] {
        let mut hair = sim(HairSimParams::default());
        let center = Vec3::new(5.02, -0.25, 0.0);
        let colliders = [HairCollider {
            transform: Affine3A::from_translation(center),
            shape,
        }];
        let input = HairStepInput {
            root: Affine3A::from_translation(Vec3::new(5.0, 0.0, 0.0)),
            colliders: &colliders,
            ..Default::default()
        };
        for _ in 0..240 {
            hair.step(DT, &input).expect("step");
        }
        let world = hair.world_positions();
        for p in &world[1..9] {
            // The final length projection may pull a point back in by less than a segment's give.
            assert!(p.distance(center) > 0.09, "{shape:?}: {p} is inside");
        }
        assert!(world[8].x < 5.0, "the guide is pushed aside: {}", world[8]);
    }
}

#[test]
fn a_teleport_carries_the_hair_along() {
    let mut hair = sim(HairSimParams::default());
    hair.step(DT, &at(Affine3A::IDENTITY)).expect("step");
    let far = at(Affine3A::from_rotation_translation(
        Quat::from_rotation_y(1.0),
        Vec3::new(500.0, 20.0, -90.0),
    ));
    for _ in 0..5 {
        hair.step(DT, &far).expect("step");
        assert!(hair.max_deflection() < 1.0e-3, "{}", hair.max_deflection());
    }
}

#[test]
fn far_from_the_origin_the_motion_is_the_same() {
    let run = |origin: Vec3| {
        let mut hair = sim(HairSimParams::default());
        for step in 0..120 {
            // Quarter-meter moves are exact at both origins.
            let x = if step % 40 < 20 { 0.25 } else { 0.0 };
            hair.step(
                DT,
                &at(Affine3A::from_translation(origin + Vec3::new(x, 0.0, 0.0))),
            )
            .expect("step");
        }
        hair.local_positions()
    };
    assert_eq!(
        bits(&run(Vec3::ZERO)),
        bits(&run(Vec3::new(16384.0, 0.0, -8192.0)))
    );
}

#[test]
fn the_same_inputs_give_the_same_bits() {
    let run = || {
        let mut hair = sim(HairSimParams::default());
        for step in 0..400 {
            hair.step(DT, &scripted(step)).expect("step");
        }
        bits(&hair.world_positions())
    };
    assert_eq!(run(), run());
}

#[test]
fn seek_equals_a_straight_run_from_any_state() {
    let mut straight = sim(HairSimParams::default());
    let mut at_150 = Vec::new();
    for step in 0..300 {
        if step == 150 {
            at_150 = bits(&straight.local_positions());
        }
        straight.advance_to(step + 1, scripted).expect("advance");
    }
    let at_300 = bits(&straight.local_positions());
    assert_ne!(at_150, at_300);

    let mut scrubbed = sim(HairSimParams::default());
    // Unrelated live motion, with a half-filled accumulator, must not leak into the seek.
    for _ in 0..37 {
        scrubbed
            .step(0.011, &at(Affine3A::from_translation(Vec3::new(9.0, 0.0, 0.0))))
            .expect("step");
    }
    scrubbed.seek(300, scripted).expect("seek");
    assert_eq!(bits(&scrubbed.local_positions()), at_300);
    scrubbed.seek(150, scripted).expect("seek back");
    assert_eq!(scrubbed.steps(), 150);
    assert_eq!(bits(&scrubbed.local_positions()), at_150);

    let saved = scrubbed.checkpoint();
    scrubbed.seek(20, scripted).expect("seek");
    scrubbed.restore(&saved).expect("same groom");
    scrubbed.advance_to(300, scripted).expect("continue");
    assert_eq!(bits(&scrubbed.local_positions()), at_300);
}

#[test]
fn preview_steps_whole_fixed_steps_and_keeps_the_rest() {
    let mut hair = sim(HairSimParams::default());
    let input = at(Affine3A::IDENTITY);
    assert_eq!(hair.step(0.010, &input), Ok(0));
    assert_eq!(hair.step(0.010, &input), Ok(1));
    assert_eq!(hair.step(1.0, &input), Ok(MAX_HAIR_SUBSTEPS));
    assert!(hair.step(0.0, &input).expect("drain") > 0);
    // A fixed schedule hands over 1/60 s rounded down to nanoseconds: one step each.
    let mut fixed = sim(HairSimParams::default());
    let tick = std::time::Duration::from_nanos(16_666_666).as_secs_f32();
    for _ in 0..1000 {
        assert_eq!(fixed.step(tick, &input), Ok(1));
    }
}

#[test]
fn drawing_between_steps_blends_the_last_two() {
    let mut hair = sim(HairSimParams::default());
    for step in 0..60 {
        hair.step(DT, &scripted(step)).expect("step");
    }
    let before = hair.local_positions();
    hair.step(DT, &scripted(60)).expect("step");
    let after = hair.local_positions();
    let (mut start, mut middle) = (Vec::new(), Vec::new());
    hair.read_local(0.0, &mut start);
    hair.read_local(0.5, &mut middle);
    for i in 0..before.len() {
        assert!(start[i].distance(before[i]) < 1.0e-6);
        assert!(middle[i].distance(before[i].lerp(after[i], 0.5)) < 1.0e-6);
    }
}

#[test]
fn a_groom_asset_simulates_in_its_own_order_and_scale() {
    let groom = GroomAsset::from_ron(include_str!("../../../../docs/formats/groom.example.groom.ron"))
        .expect("example groom");
    let mut hair = HairGuideSim::from_groom(&groom, HairSimParams::default()).expect("simulator");
    let points: Vec<Vec3> = groom
        .guides
        .iter()
        .flat_map(|g| g.points.iter().map(|&p| Vec3::from(p)))
        .collect();
    assert_eq!(hair.local_positions(), points);
    let scaled = Affine3A::from_scale_rotation_translation(
        Vec3::new(2.0, 1.5, 2.0),
        Quat::from_rotation_y(0.7),
        Vec3::ONE,
    );
    for _ in 0..30 {
        hair.step(DT, &at(scaled)).expect("step");
    }
    assert!(hair.max_deflection() < 1.0e-3, "{}", hair.max_deflection());
}

#[test]
fn coincident_points_stay_finite() {
    let rest = [Vec3::ZERO, Vec3::ZERO, Vec3::NEG_Y * 0.1, Vec3::NEG_Y * 0.1];
    let mut hair = HairGuideSim::from_guides(&rest, &[0, 4], HairSimParams::default()).expect("simulator");
    for step in 0..120 {
        hair.step(DT, &scripted(step)).expect("step");
    }
    assert!(hair.local_positions().iter().all(|p| p.is_finite()));
}

#[test]
fn bad_inputs_are_refused_and_change_nothing() {
    let mut hair = sim(HairSimParams::default());
    hair.step(DT, &scripted(0)).expect("step");
    let saved = hair.checkpoint();
    let ok = at(Affine3A::IDENTITY);
    assert_eq!(hair.step(f32::NAN, &ok), Err(HairSimError::Value("dt")));
    assert_eq!(hair.step(-DT, &ok), Err(HairSimError::Value("dt")));
    assert_eq!(
        hair.step(DT, &at(Affine3A::from_scale(Vec3::ZERO))),
        Err(HairSimError::Value("root"))
    );
    let gale = HairStepInput {
        wind: Vec3::splat(f32::INFINITY),
        ..ok
    };
    assert_eq!(hair.step(DT, &gale), Err(HairSimError::Value("wind")));
    let many = [HairCollider {
        transform: Affine3A::IDENTITY,
        shape: ColliderShape::Sphere { radius: 0.1 },
    }; MAX_HAIR_COLLIDERS + 1];
    let crowded = HairStepInput {
        colliders: &many,
        ..ok
    };
    assert_eq!(
        hair.step(DT, &crowded),
        Err(HairSimError::TooManyColliders(MAX_HAIR_COLLIDERS + 1))
    );
    assert_eq!(hair.checkpoint(), saved);

    let bad = HairSimParams {
        stiffness: 1.5,
        ..Default::default()
    };
    assert_eq!(hair.set_params(bad), Err(HairSimError::Value("stiffness")));
    assert!(HairGuideSim::from_guides(&[Vec3::ZERO], &[0, 1], HairSimParams::default()).is_err());
    assert!(HairGuideSim::from_guides(&[Vec3::ZERO; 4], &[0, 3], HairSimParams::default()).is_err());
    let long = vec![Vec3::ZERO; MAX_HAIR_SIM_POINTS + 1];
    assert_eq!(
        HairGuideSim::from_guides(&long, &[0, long.len() as u32], HairSimParams::default()).err(),
        Some(HairSimError::TooManyPoints(long.len()))
    );
    let mut other = HairGuideSim::from_guides(&[Vec3::ZERO, Vec3::Y], &[0, 2], HairSimParams::default())
        .expect("simulator");
    assert_eq!(other.restore(&saved), Err(HairSimError::Checkpoint));
}

#[test]
fn the_fraction_covers_the_kept_remainder_and_stays_in_range() {
    let mut hair = sim(HairSimParams::default());
    assert_eq!(hair.step(DT * 1.5, &at(Affine3A::IDENTITY)), Ok(1));
    assert!((hair.fraction(0.0) - 0.5).abs() < 1.0e-3);
    assert!((hair.fraction(DT * 0.25) - 0.75).abs() < 1.0e-3);
    assert_eq!(hair.fraction(1.0), 1.0);
    assert_eq!(hair.fraction(-1.0), 0.0);
    assert_eq!(hair.fraction(f32::NAN), 0.0);
}

#[test]
fn a_mirrored_root_keeps_every_pose_finite() {
    let scaled = |x: f32| Affine3A::from_scale(Vec3::new(x, 1.0, 1.0));
    // Half way to the mirror image, and a remainder that puts a substep on the zero crossing.
    for (dt, mirrored) in [(2.0 * DT, -1.0), (0.03, -0.8)] {
        let mut hair = sim(HairSimParams::default());
        hair.step(DT, &at(scaled(1.0))).expect("upright");
        hair.step(dt, &at(scaled(mirrored))).expect("mirrored");
        let mut points = Vec::new();
        for alpha in [0.0, 0.5, 1.0] {
            hair.read_local(alpha, &mut points);
            assert!(
                points.iter().all(|p| p.is_finite()),
                "{dt} at {alpha}: {points:?}"
            );
        }
        // A teleport maps the points through the old scale.
        let far = Affine3A::from_translation(Vec3::new(1.0e4, 0.0, 0.0)) * scaled(mirrored);
        hair.step(DT, &at(far)).expect("teleport");
        assert!(hair.world_positions().iter().all(|p| p.is_finite()));
        assert!(hair.local_positions().iter().all(|p| p.is_finite()));
    }
}
