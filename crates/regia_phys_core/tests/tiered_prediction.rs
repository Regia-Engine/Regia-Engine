// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for distance-tiered physics prediction (ADR-16727):
//! - default off (`TieredPredictionConfig::enabled == false`) leaves whole-world rewind bit-identical;
//! - `World` island queries and `World::step_body_subset` cut solver constraint work while matching
//!   full-world stepping bit for bit on isolated Near islands;
//! - Near bodies rewind and re-simulate selectively;
//! - Mid-range bodies snap without rewinding and emit corrections for smooth blending;
//! - Far bodies linearly extrapolate from the authoritative state (clamped to `max_extrapolate_ticks`,
//!   with optional gravity);
//! - whole-island coherence keeps touching/jointed bodies in one tier, hysteresis prevents boundary
//!   thrashing, and parent-space smoothing follows moving parent bodies.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::det_math::PinnedLibm;
use regia_phys_core::linalg::{Quaternion, Transform};
use regia_phys_core::predict::{
    Authority, BodyState, PredictionSettings, PredictionTier, Predictor, ReconcileReport,
    TieredPredictionConfig, apply_body_state, extrapolate_body_state,
};
use regia_phys_core::smoothing::{Correction, CorrectionSmoother, SmoothingSettings, interpolate_in_parent};
use regia_phys_core::world_snapshot::WorldCommand;
use regia_phys_core::{BodyDef, BodyId, BodyType, Shape, ShapeDef, StateHash, Vec3, World, WorldDef};

const DT: f32 = 1.0 / 60.0;

/// Creates a ground plane plus three spatially separated dynamic groups:
/// - `near`: two stacked boxes near the origin (`x = 0..2`, `d < 10 m`);
/// - `mid`: two spheres at `x = 50 m` (`30 m < d <= 100 m`);
/// - `far`: two spheres at `x = 160 m` (`d > 100 m`), moving laterally.
fn three_zone_world() -> (World, Vec<BodyId>, Vec<BodyId>, Vec<BodyId>) {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();

    let mut near = Vec::new();
    for k in 0..2 {
        let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
        shape.density = 1000.0;
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(0.0, 0.55 + k as f32 * 1.05, 0.0),
                shape,
            ))
            .unwrap();
        near.push(id);
    }

    let mut mid = Vec::new();
    for k in 0..2 {
        let mut shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5));
        shape.density = 1000.0;
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(50.0 + k as f32 * 2.5, 1.5, 0.0),
                shape,
            ))
            .unwrap();
        mid.push(id);
    }

    let mut far = Vec::new();
    for k in 0..2 {
        let mut shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5));
        shape.density = 1000.0;
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(160.0 + k as f32 * 3.0, 5.0, 0.0),
                shape,
            ))
            .unwrap();
        world.set_linear_velocity(id, Vec3::new(4.0, 0.0, -2.0));
        far.push(id);
    }

    (world, near, mid, far)
}

fn tiered_settings() -> PredictionSettings {
    PredictionSettings {
        dt: DT,
        strict_check: true,
        tiered: TieredPredictionConfig {
            enabled: true,
            near_radius_m: 30.0,
            mid_radius_m: 100.0,
            hysteresis_m: 2.0,
            max_extrapolate_ticks: 16,
            extrapolate_with_gravity: false,
            mid_blend_scale: 1.0,
        },
        ..PredictionSettings::default()
    }
}

fn step_n(predictor: &mut Predictor, world: &mut World, ticks: u64) {
    for _ in 0..ticks {
        let tick = world.step_count();
        predictor.step(world, tick, &[]).unwrap();
    }
}

#[test]
fn tiered_is_off_by_default_and_matches_whole_world_rewind() {
    let default = PredictionSettings::default();
    assert!(!default.tiered.enabled, "tiered prediction must default to off");

    let (mut world, near, mid, _far) = three_zone_world();
    let mut predictor = Predictor::new(PredictionSettings {
        dt: DT,
        strict_check: true,
        ..PredictionSettings::default()
    })
    .unwrap();
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 40);

    // With tiered off, a mid-range discrepancy still triggers a classic whole-world Resimulated.
    let tick = 34;
    let body = mid[0];
    let mut auth = predictor.recorded(tick, body).unwrap();
    auth.position.x += 0.5;
    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&[(body, auth)]))
        .unwrap();
    assert!(
        matches!(report, ReconcileReport::Resimulated { ticks: 6, .. }),
        "expected classic Resimulated when tiered is off, got {report:?}"
    );
    assert_eq!(predictor.stats().tiered_reconciles, 0);
    let _ = near;
}

#[test]
fn invalid_tiered_config_is_rejected() {
    for bad in [
        TieredPredictionConfig {
            enabled: true,
            near_radius_m: -1.0,
            ..TieredPredictionConfig::default()
        },
        TieredPredictionConfig {
            enabled: true,
            near_radius_m: 80.0,
            mid_radius_m: 40.0,
            ..TieredPredictionConfig::default()
        },
        TieredPredictionConfig {
            enabled: true,
            hysteresis_m: -0.5,
            ..TieredPredictionConfig::default()
        },
        TieredPredictionConfig {
            enabled: true,
            mid_blend_scale: 0.0,
            ..TieredPredictionConfig::default()
        },
    ] {
        let s = PredictionSettings {
            tiered: bad,
            ..PredictionSettings::default()
        };
        assert!(Predictor::new(s).is_err(), "expected invalid config: {bad:?}");
    }
}

#[test]
fn island_queries_and_subset_step_match_full_step_and_cut_constraints() {
    let (mut world_full, near_full, _mid_full, _far_full) = three_zone_world();
    let (mut world_sub, near_sub, mid_sub, far_sub) = three_zone_world();

    // Add 16 extra distant dynamic boxes in both worlds so full-world solving has substantial cost.
    for w in [&mut world_full, &mut world_sub] {
        for k in 0..16 {
            let mut shape = ShapeDef::new(Shape::cuboid(0.4, 0.4, 0.4));
            shape.density = 1000.0;
            w.create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(90.0 + (k % 4) as f32 * 2.0, 0.5 + (k / 4) as f32 * 0.9, 0.0),
                shape,
            ))
            .unwrap();
        }
    }

    // Settle for 30 ticks so stacks form touching islands.
    for _ in 0..30 {
        world_full.step(DT);
        world_sub.step(DT);
    }
    assert_eq!(world_full.state_hash(), world_sub.state_hash());

    // Island queries: the two stacked Near boxes share one island.
    let island_a = world_sub.body_island_id(near_sub[0]).expect("near[0] island");
    let island_b = world_sub.body_island_id(near_sub[1]).expect("near[1] island");
    assert_eq!(island_a, island_b, "stacked near boxes must share one island");
    let mut members = Vec::new();
    world_sub.body_island_members(near_sub[0], &mut members);
    assert_eq!(members, near_sub);

    // Build active mask: Near bodies + static ground only.
    let mut mask = vec![false; world_sub.body_count()];
    for (i, slot) in mask.iter_mut().enumerate() {
        let id = BodyId::from_index(i as u32);
        if world_sub.is_alive(id) && world_sub.body_type(id) != BodyType::Dynamic {
            *slot = true;
        }
    }
    for &id in &near_sub {
        mask[id.index()] = true;
    }

    let mid_before = BodyState::read(&world_sub, mid_sub[0]);
    let far_before = BodyState::read(&world_sub, far_sub[0]);

    let mut full_constraints = 0usize;
    let mut sub_constraints = 0usize;
    for _ in 0..10 {
        world_full.step(DT);
        full_constraints += world_full.last_solve_stats().constraints;
        world_sub.step_body_subset(DT, &mask);
        sub_constraints += world_sub.last_solve_stats().constraints;
    }

    assert!(
        sub_constraints < full_constraints / 3,
        "subset step must cut solved constraints dramatically: sub={sub_constraints}, full={full_constraints}"
    );
    // Near bodies match full-world stepping bit for bit.
    for (&nf, &ns) in near_full.iter().zip(&near_sub) {
        assert!(
            BodyState::read(&world_full, nf).bits_eq(&BodyState::read(&world_sub, ns)),
            "isolated near body {ns:?} must match full step bit-for-bit"
        );
    }
    // Skipped mid/far bodies did not move during subset steps.
    assert!(BodyState::read(&world_sub, mid_sub[0]).bits_eq(&mid_before));
    assert!(BodyState::read(&world_sub, far_sub[0]).bits_eq(&far_before));
}

#[test]
fn mid_only_mismatch_skips_rewind_and_snaps_present_state() {
    let (mut world, near, mid, far) = three_zone_world();
    let mut predictor = Predictor::new(tiered_settings()).unwrap();
    predictor.set_focus_position(Vec3::ZERO);
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 40);

    let near_before = BodyState::read(&world, near[0]);
    let mid_before = BodyState::read(&world, mid[0]);
    let far_before = BodyState::read(&world, far[0]);

    let tick = 34;
    let delta = Vec3::new(0.6, 0.0, -0.3);
    let mut auth = predictor.recorded(tick, mid[0]).unwrap();
    auth.position += delta;

    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&[(mid[0], auth)]))
        .unwrap();

    let ReconcileReport::Tiered {
        from_tick,
        near_ticks,
        near_corrected,
        mid_snapped,
        far_extrapolated,
        bodies_corrected,
        ..
    } = report
    else {
        panic!("expected Tiered report, got {report:?}");
    };
    assert_eq!(from_tick, None, "mid-only mismatch must not restore a checkpoint");
    assert_eq!(near_ticks, 0, "mid-only mismatch must run zero rewind ticks");
    assert_eq!(near_corrected, 0);
    assert_eq!(mid_snapped, 1);
    assert_eq!(far_extrapolated, 0);
    assert_eq!(bodies_corrected, 1);

    // Near and Far are untouched.
    assert!(BodyState::read(&world, near[0]).bits_eq(&near_before));
    assert!(BodyState::read(&world, far[0]).bits_eq(&far_before));
    // Mid snapped by the delta and emitted a Mid correction for the smoother.
    let mid_after = BodyState::read(&world, mid[0]);
    assert!((mid_after.position - (mid_before.position + delta)).length() < 1e-5);
    assert_eq!(predictor.corrections().len(), 1);
    assert_eq!(predictor.corrections()[0].id, mid[0]);
    assert_eq!(predictor.corrections()[0].tier, PredictionTier::Mid);
    assert_eq!(predictor.stats().skipped_whole_world_rewinds, 1);
    assert_eq!(predictor.stats().mid_snaps, 1);
    assert_eq!(predictor.stats().resim_ticks_total, 0);
}

#[test]
fn far_only_mismatch_skips_rewind_and_extrapolates_linearly() {
    let (mut world, near, mid, far) = three_zone_world();
    let mut predictor = Predictor::new(tiered_settings()).unwrap();
    predictor.set_focus_position(Vec3::ZERO);
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 40);

    let near_before = BodyState::read(&world, near[0]);
    let mid_before = BodyState::read(&world, mid[0]);

    let tick = 34;
    let auth = BodyState {
        position: Vec3::new(165.0, 6.0, 2.0),
        rotation: Quaternion::IDENTITY,
        linear_velocity: Vec3::new(6.0, 0.0, -3.0),
        angular_velocity: Vec3::new(0.0, 2.0, 0.0),
    };
    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&[(far[0], auth)]))
        .unwrap();

    let ReconcileReport::Tiered {
        from_tick,
        near_ticks,
        near_corrected,
        mid_snapped,
        far_extrapolated,
        ..
    } = report
    else {
        panic!("expected Tiered report, got {report:?}");
    };
    assert_eq!(from_tick, None);
    assert_eq!(near_ticks, 0);
    assert_eq!(near_corrected, 0);
    assert_eq!(mid_snapped, 0);
    assert_eq!(far_extrapolated, 1);

    let expected = extrapolate_body_state(&auth, 6.0 * DT, None);
    let actual = BodyState::read(&world, far[0]);
    assert!((actual.position - expected.position).length() < 1e-5);
    assert!((actual.linear_velocity - expected.linear_velocity).length() < 1e-5);
    assert!((actual.rotation.v - expected.rotation.v).length() < 1e-5);
    assert!(BodyState::read(&world, near[0]).bits_eq(&near_before));
    assert!(BodyState::read(&world, mid[0]).bits_eq(&mid_before));
    assert_eq!(predictor.corrections()[0].tier, PredictionTier::Far);
    assert_eq!(predictor.stats().skipped_whole_world_rewinds, 1);
    assert_eq!(predictor.stats().far_extrapolations, 1);
}

#[test]
fn far_extrapolation_clamps_to_max_ticks_and_supports_gravity() {
    let mut s = tiered_settings();
    s.tiered.max_extrapolate_ticks = 4;
    s.tiered.extrapolate_with_gravity = true;

    let (mut world, _near, _mid, far) = three_zone_world();
    let gravity = world.def().gravity;
    let mut predictor = Predictor::new(s).unwrap();
    predictor.set_focus_position(Vec3::ZERO);
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 40);

    // Authority is 10 ticks old, but max_extrapolate_ticks is 4.
    let tick = 30;
    let auth = BodyState {
        position: Vec3::new(170.0, 20.0, 0.0),
        rotation: Quaternion::IDENTITY,
        linear_velocity: Vec3::new(3.0, 1.0, 0.0),
        angular_velocity: Vec3::ZERO,
    };
    let report = predictor
        .reconcile(&mut world, tick, Authority::Bodies(&[(far[0], auth)]))
        .unwrap();
    assert!(matches!(
        report,
        ReconcileReport::Tiered {
            far_extrapolated: 1,
            near_ticks: 0,
            ..
        }
    ));

    let expected = extrapolate_body_state(&auth, 4.0 * DT, Some(gravity));
    let actual = BodyState::read(&world, far[0]);
    assert!((actual.position - expected.position).length() < 1e-5);
    assert!((actual.linear_velocity - expected.linear_velocity).length() < 1e-5);
}

#[test]
fn near_mismatch_resims_near_only_and_cuts_solver_constraints() {
    // Build a world with a Near stack plus 20 Mid/Far stacked bodies.
    let make_world = || {
        let (mut w, near, mid, far) = three_zone_world();
        for k in 0..20 {
            let mut shape = ShapeDef::new(Shape::cuboid(0.4, 0.4, 0.4));
            shape.density = 1000.0;
            w.create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(60.0 + (k % 5) as f32 * 2.0, 0.5 + (k / 5) as f32 * 0.9, 0.0),
                shape,
            ))
            .unwrap();
        }
        (w, near, mid, far)
    };

    let (mut w_full, near_full, _, _) = make_world();
    let mut p_full = Predictor::new(PredictionSettings {
        dt: DT,
        strict_check: true,
        ..PredictionSettings::default()
    })
    .unwrap();
    p_full.track_all(&w_full);
    step_n(&mut p_full, &mut w_full, 40);

    let (mut w_tiered, near_tiered, mid_tiered, far_tiered) = make_world();
    let mut p_tiered = Predictor::new(tiered_settings()).unwrap();
    p_tiered.set_focus_position(Vec3::ZERO);
    p_tiered.track_all(&w_tiered);
    step_n(&mut p_tiered, &mut w_tiered, 40);

    let mid_before = BodyState::read(&w_tiered, mid_tiered[0]);
    let far_before = BodyState::read(&w_tiered, far_tiered[0]);

    let tick = 32;
    let mut auth = p_tiered.recorded(tick, near_tiered[0]).unwrap();
    auth.position.x += 0.4;

    let full_rep = p_full
        .reconcile(&mut w_full, tick, Authority::Bodies(&[(near_full[0], auth)]))
        .unwrap();
    assert!(matches!(full_rep, ReconcileReport::Resimulated { ticks: 8, .. }));

    let tiered_rep = p_tiered
        .reconcile(&mut w_tiered, tick, Authority::Bodies(&[(near_tiered[0], auth)]))
        .unwrap();
    let ReconcileReport::Tiered {
        from_tick,
        near_ticks,
        near_corrected,
        mid_snapped,
        far_extrapolated,
        ..
    } = tiered_rep
    else {
        panic!("expected Tiered report, got {tiered_rep:?}");
    };
    assert_eq!(from_tick, Some(tick));
    assert_eq!(near_ticks, 8);
    assert!(near_corrected >= 1);
    assert_eq!(mid_snapped, 0);
    assert_eq!(far_extrapolated, 0);

    // Near bodies match the whole-world rewind bit for bit!
    for (&nf, &nt) in near_full.iter().zip(&near_tiered) {
        assert!(
            BodyState::read(&w_full, nf).bits_eq(&BodyState::read(&w_tiered, nt)),
            "near body {nt:?} must match full rewind bit-for-bit"
        );
    }
    // Mid and Far bodies kept their pre-rewind present states.
    assert!(BodyState::read(&w_tiered, mid_tiered[0]).bits_eq(&mid_before));
    assert!(BodyState::read(&w_tiered, far_tiered[0]).bits_eq(&far_before));
    assert!(
        p_tiered.stats().last_resim_constraints < p_full.stats().last_resim_constraints / 2,
        "tiered near-only rewind must solve far fewer constraints: tiered={} vs full={}",
        p_tiered.stats().last_resim_constraints,
        p_full.stats().last_resim_constraints
    );
}

#[test]
fn mixed_near_mid_far_reconcile_handles_every_tier_in_one_call() {
    let (mut world, near, mid, far) = three_zone_world();
    let mut predictor = Predictor::new(tiered_settings()).unwrap();
    predictor.set_focus_position(Vec3::ZERO);
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 40);

    let tick = 35;
    let mut auth_near = predictor.recorded(tick, near[0]).unwrap();
    auth_near.position.x += 0.3;
    let mut auth_mid = predictor.recorded(tick, mid[0]).unwrap();
    auth_mid.position.z += 0.4;
    let mut auth_far = predictor.recorded(tick, far[0]).unwrap();
    auth_far.position.x += 1.0;

    let report = predictor
        .reconcile(
            &mut world,
            tick,
            Authority::Bodies(&[(near[0], auth_near), (mid[0], auth_mid), (far[0], auth_far)]),
        )
        .unwrap();

    let ReconcileReport::Tiered {
        from_tick,
        near_ticks,
        near_corrected,
        mid_snapped,
        far_extrapolated,
        ..
    } = report
    else {
        panic!("expected Tiered report, got {report:?}");
    };
    assert_eq!(from_tick, Some(tick));
    assert_eq!(near_ticks, 5);
    assert!(near_corrected >= 1);
    assert_eq!(mid_snapped, 1);
    assert_eq!(far_extrapolated, 1);

    // Reference check for Near body: matches plain world with that correction at tick 35.
    let (mut reference, ref_near, _, _) = three_zone_world();
    for _ in 0..tick {
        reference.step(DT);
    }
    apply_body_state(&mut reference, ref_near[0], &auth_near);
    for _ in tick..40 {
        reference.step(DT);
    }
    assert!(BodyState::read(&world, near[0]).bits_eq(&BodyState::read(&reference, ref_near[0])));
}

#[test]
fn whole_island_coherence_and_hysteresis_and_focus_body_pinning() {
    let mut world = World::new(WorldDef {
        enable_sleep: false,
        substeps: 4,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();

    // Two touching boxes straddling the 30 m boundary: box_a at x = 29.6 (Near), box_b at x = 30.6 (would be Mid alone).
    let mut shape = ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5));
    shape.density = 1000.0;
    let box_a = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(29.6, 0.5, 0.0),
            shape.clone(),
        ))
        .unwrap();
    let box_b = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(30.55, 0.5, 0.0),
            shape.clone(),
        ))
        .unwrap();
    // Separate box at x = 200 m (Far unless pinned as a focus body).
    let far_box = world
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(200.0, 0.5, 0.0),
            shape,
        ))
        .unwrap();

    let mut predictor = Predictor::new(tiered_settings()).unwrap();
    predictor.set_focus_position(Vec3::ZERO);
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 5);

    predictor.classify_tiers(&world);
    assert_eq!(predictor.body_tier(box_a), Some(PredictionTier::Near));
    assert_eq!(
        predictor.body_tier(box_b),
        Some(PredictionTier::Near),
        "touching island-mate must inherit Near tier"
    );
    assert_eq!(predictor.body_tier(far_box), Some(PredictionTier::Far));

    // Hysteresis: move focus to x = -1.5 so box_a is at 31.1 m (within near_radius 30 + hysteresis 2 = 32 m).
    predictor.set_focus_position(Vec3::new(-1.5, 0.0, 0.0));
    predictor.classify_tiers(&world);
    assert_eq!(
        predictor.body_tier(box_a),
        Some(PredictionTier::Near),
        "hysteresis must keep Near body in Near until past near_radius + hysteresis"
    );

    // Move focus to x = -5.0 so both boxes are > 32 m: now both drop to Mid together.
    predictor.set_focus_position(Vec3::new(-5.0, 0.0, 0.0));
    predictor.classify_tiers(&world);
    assert_eq!(predictor.body_tier(box_a), Some(PredictionTier::Mid));
    assert_eq!(predictor.body_tier(box_b), Some(PredictionTier::Mid));

    // Pinning far_box as a focus body promotes it to Near even at x = 200 m.
    predictor.set_focus_bodies(&[far_box]);
    predictor.classify_tiers(&world);
    assert_eq!(predictor.body_tier(far_box), Some(PredictionTier::Near));
}

#[test]
fn tiered_reconcile_is_deterministic_across_runs() {
    let run_once = || {
        let (mut world, near, mid, far) = three_zone_world();
        let mut predictor = Predictor::new(tiered_settings()).unwrap();
        predictor.set_focus_position(Vec3::ZERO);
        predictor.track_all(&world);
        for t in 0..45u64 {
            let cmds = if t == 15 {
                vec![WorldCommand::SetLinearVelocity {
                    id: near[0],
                    velocity: Vec3::new(1.0, 2.0, 0.0),
                }]
            } else {
                vec![]
            };
            predictor.step(&mut world, t, &cmds).unwrap();
        }
        let mut a_near = predictor.recorded(40, near[0]).unwrap();
        a_near.position.x += 0.25;
        let mut a_mid = predictor.recorded(40, mid[0]).unwrap();
        a_mid.position.z -= 0.35;
        let mut a_far = predictor.recorded(40, far[0]).unwrap();
        a_far.position.x += 0.8;
        predictor
            .reconcile(
                &mut world,
                40,
                Authority::Bodies(&[(near[0], a_near), (mid[0], a_mid), (far[0], a_far)]),
            )
            .unwrap();
        step_n(&mut predictor, &mut world, 15);
        world.state_hash()
    };

    assert_eq!(run_once(), run_once());
}

#[test]
fn parent_space_smoothing_and_interpolation_follow_moving_parent() {
    let mut smoother = CorrectionSmoother::new(SmoothingSettings::default()).unwrap();
    let parent_t0 = Transform::new(Vec3::new(10.0, 0.0, 0.0), Quaternion::IDENTITY);
    let local_shown = Transform::from_translation(Vec3::new(0.4, 1.0, 0.0));
    let local_corrected = Transform::from_translation(Vec3::new(0.0, 1.0, 0.0));
    let shown = parent_t0.mul_transform(local_shown);
    let corrected = parent_t0.mul_transform(local_corrected);

    assert_eq!(
        smoother.correct_in_parent(7, parent_t0, shown, parent_t0, corrected),
        Correction::Smoothed
    );

    // Parent moves +20 m in X and rotates 90 degrees around Y while error bleeds halfway off.
    let q90 = Quaternion::from_axis_angle(Vec3::Y, core::f32::consts::FRAC_PI_2, &PinnedLibm);
    let parent_t1 = Transform::new(Vec3::new(30.0, 0.0, 0.0), q90);
    let sim_t1 = parent_t1.mul_transform(local_corrected);
    smoother.advance(0.075);
    let disp = smoother.display_in_parent(7, parent_t1, sim_t1);

    // Local error (0.2, 0, 0) rotated 90 deg around Y maps to (0, 0, -0.2) in world space!
    let expected = parent_t1.mul_transform(Transform::from_translation(Vec3::new(0.2, 1.0, 0.0)));
    assert!(
        (disp.p - expected.p).length() < 1e-4,
        "parent-space display {:?} expected {:?}",
        disp.p,
        expected.p
    );

    // Parent-space interpolation helper between two snapshots on a moving parent.
    let child_a = parent_t0.mul_transform(Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)));
    let child_b = parent_t1.mul_transform(Transform::from_translation(Vec3::new(1.0, 1.0, 0.0)));
    let interp = interpolate_in_parent(parent_t0, child_a, parent_t1, child_b, parent_t1, 0.5);
    let want = parent_t1.mul_transform(Transform::from_translation(Vec3::new(0.5, 1.0, 0.0)));
    assert!((interp.p - want.p).length() < 1e-4);
}

#[test]
fn mid_repeated_authority_packets_do_not_double_apply_delta() {
    let (mut world, _near, mid, _far) = three_zone_world();
    let mut predictor = Predictor::new(tiered_settings()).unwrap();
    predictor.set_focus_position(Vec3::ZERO);
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 40);

    let delta = Vec3::new(0.6, 0.0, -0.3);
    let mut auth34 = predictor.recorded(34, mid[0]).unwrap();
    let mut auth36 = predictor.recorded(36, mid[0]).unwrap();
    let mut auth38 = predictor.recorded(38, mid[0]).unwrap();
    auth34.position += delta;
    auth36.position += delta;
    auth38.position += delta;

    let before_present = BodyState::read(&world, mid[0]);
    let report34 = predictor
        .reconcile(&mut world, 34, Authority::Bodies(&[(mid[0], auth34)]))
        .unwrap();
    assert!(matches!(report34, ReconcileReport::Tiered { mid_snapped: 1, .. }));
    let after34 = BodyState::read(&world, mid[0]);
    assert!((after34.position - (before_present.position + delta)).length() < 1e-4);

    // Step forward and deliver matching shifted authority for ticks 36 and 38: intermediate
    // history slots must already carry the tick-34 delta so it is not added a second or third time.
    step_n(&mut predictor, &mut world, 2);
    let expected36 = BodyState::read(&world, mid[0]);
    let report36 = predictor
        .reconcile(&mut world, 36, Authority::Bodies(&[(mid[0], auth36)]))
        .unwrap();
    assert!(
        matches!(report36, ReconcileReport::Within { .. }),
        "tick 36 matching shifted Mid trajectory must not re-snap: {report36:?}"
    );
    assert!((BodyState::read(&world, mid[0]).position - expected36.position).length() < 1e-4);

    step_n(&mut predictor, &mut world, 2);
    let expected38 = BodyState::read(&world, mid[0]);
    let report38 = predictor
        .reconcile(&mut world, 38, Authority::Bodies(&[(mid[0], auth38)]))
        .unwrap();
    assert!(
        matches!(report38, ReconcileReport::Within { .. }),
        "tick 38 matching shifted Mid trajectory must not re-snap: {report38:?}"
    );
    assert!((BodyState::read(&world, mid[0]).position - expected38.position).length() < 1e-4);
    assert_eq!(predictor.stats().mid_snaps, 1);
}

#[test]
fn far_repeated_authority_packets_follow_extrapolated_trajectory_cleanly() {
    let (mut world, _near, _mid, far) = three_zone_world();
    let mut predictor = Predictor::new(tiered_settings()).unwrap();
    predictor.set_focus_position(Vec3::ZERO);
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 40);

    let auth34 = BodyState {
        position: Vec3::new(165.0, 6.0, 2.0),
        rotation: Quaternion::IDENTITY,
        linear_velocity: Vec3::new(6.0, 0.0, -3.0),
        angular_velocity: Vec3::new(0.0, 2.0, 0.0),
    };
    let auth36 = extrapolate_body_state(&auth34, 2.0 * DT, None);
    let auth38 = extrapolate_body_state(&auth34, 4.0 * DT, None);

    let report34 = predictor
        .reconcile(&mut world, 34, Authority::Bodies(&[(far[0], auth34)]))
        .unwrap();
    assert!(matches!(
        report34,
        ReconcileReport::Tiered {
            far_extrapolated: 1,
            ..
        }
    ));

    step_n(&mut predictor, &mut world, 2);
    let report36 = predictor
        .reconcile(&mut world, 36, Authority::Bodies(&[(far[0], auth36)]))
        .unwrap();
    assert!(
        matches!(report36, ReconcileReport::Within { .. }),
        "tick 36 matching extrapolated Far trajectory must not re-extrapolate: {report36:?}"
    );

    step_n(&mut predictor, &mut world, 2);
    let report38 = predictor
        .reconcile(&mut world, 38, Authority::Bodies(&[(far[0], auth38)]))
        .unwrap();
    assert!(
        matches!(report38, ReconcileReport::Within { .. }),
        "tick 38 matching extrapolated Far trajectory must not re-extrapolate: {report38:?}"
    );
    assert_eq!(predictor.stats().far_extrapolations, 1);
}

#[test]
fn a_mid_body_that_fell_asleep_stays_at_rest_after_a_near_rewind() {
    let mut world = World::new(WorldDef::default());
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .unwrap();
    let mut add_box = |x: f32| {
        world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(x, 0.5, 0.0),
                ShapeDef::new(Shape::cuboid(0.5, 0.5, 0.5)),
            ))
            .unwrap()
    };
    let (near, mid) = (add_box(0.0), add_box(50.0));
    world.set_linear_velocity(mid, Vec3::new(3.0, 0.0, 0.0));
    let mut predictor = Predictor::new(PredictionSettings {
        window_ticks: 150,
        max_resim_ticks_per_frame: 400,
        ..tiered_settings()
    })
    .unwrap();
    predictor.set_focus_position(Vec3::ZERO);
    predictor.track_all(&world);
    step_n(&mut predictor, &mut world, 10);
    assert!(world.linear_velocity(mid).x > 1.0);
    step_n(&mut predictor, &mut world, 120);
    assert!(!world.is_awake(mid));
    let rest = world.position(mid);

    let mut authority = predictor.recorded(10, near).unwrap();
    authority.position.x += 0.3;
    predictor
        .reconcile(&mut world, 10, Authority::Bodies(&[(near, authority)]))
        .unwrap();
    assert_eq!(world.linear_velocity(mid), Vec3::ZERO);
    assert_eq!(world.angular_velocity(mid), Vec3::ZERO);
    step_n(&mut predictor, &mut world, 30);
    assert!((world.position(mid) - rest).length() < 1e-2);
}
