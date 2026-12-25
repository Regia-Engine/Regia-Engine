// SPDX-License-Identifier: MPL-2.0
//! Tests for the `regia_physics::prediction` facade (ADR-14720): rapier is refused with
//! `unsupported_backend`, entity bindings drive the core predictor, an injected error past threshold
//! re-simulates and hands the correction to the smoother, and the stats add up.

use regia_ecs::prelude::*;
use regia_phys_core::predict::{PredictionSettings, ReconcileReport};
use regia_phys_core::smoothing::SmoothingSettings;
use regia_phys_core::{BodyDef, BodyId, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};
use regia_physics::prediction::{PhysicsPrediction, PredictionBackend, PredictionFacadeError};

fn world() -> (World, Vec<BodyId>) {
    let mut world = World::new(WorldDef {
        enable_sleep: true,
        substeps: 4,
        ..WorldDef::default()
    });
    world
        .create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        ))
        .expect("ground");
    let mut ids = Vec::new();
    for k in 0..4 {
        let shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4));
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(k as f32 * 1.5, 2.0 + k as f32, 0.0),
                shape,
            ))
            .expect("sphere");
        ids.push(id);
    }
    (world, ids)
}

fn prediction() -> (PhysicsPrediction, Vec<Entity>) {
    let (world, ids) = world();
    let mut p = PhysicsPrediction::new(
        PredictionBackend::PhysCore,
        world,
        PredictionSettings::default(),
        SmoothingSettings::default(),
    )
    .expect("physics predictor");
    let mut ecs = regia_ecs::prelude::World::new();
    let entities: Vec<Entity> = ids
        .iter()
        .map(|&id| {
            let e = ecs.spawn_empty().id();
            p.bind(e, id).expect("bind entity");
            e
        })
        .collect();
    (p, entities)
}

#[test]
fn rapier_backend_is_unsupported() {
    let (world, _) = world();
    let err = PhysicsPrediction::new(
        PredictionBackend::Rapier,
        world,
        PredictionSettings::default(),
        SmoothingSettings::default(),
    )
    .err()
    .expect("unsupported backend");
    assert_eq!(
        err,
        PredictionFacadeError::UnsupportedBackend(PredictionBackend::Rapier)
    );
    assert_eq!(err.code(), "unsupported_backend");
}

#[test]
fn bindings_are_sorted_and_exclusive() {
    let (mut p, entities) = prediction();
    let bits: Vec<u64> = p.bindings().iter().map(|(e, _)| e.to_bits()).collect();
    let mut sorted = bits.clone();
    sorted.sort_unstable();
    assert_eq!(bits, sorted);
    let body = p.body_of(entities[0]).expect("bound body");
    assert_eq!(p.entity_of(body), Some(entities[0]));
    let err = p.bind(entities[1], body).expect_err("invalid binding or tick");
    assert_eq!(err.code(), "body_already_bound");
    assert_eq!(p.unbind(entities[0]), Some(body));
    assert!(p.body_of(entities[0]).is_none());
    assert_eq!(p.predictor().tracked().len(), 4);
}

#[test]
fn injected_error_resimulates_and_smooths() {
    let (mut p, entities) = prediction();
    for _ in 0..40 {
        p.step(&[]).expect("fixed step");
    }
    let e = entities[2];
    let before = p.display(e).expect("bound body");
    let report = p.inject_error(e, 6, Vec3::new(0.5, 0.0, 0.0)).expect("reconcile");
    match report {
        ReconcileReport::Resimulated { from_tick, ticks, .. } => {
            assert_eq!(from_tick, 34);
            assert_eq!(ticks, 6);
        }
        other => panic!("expected a re-simulation, got {other:?}"),
    }
    let body = p.body_of(e).expect("bound body");
    let sim = p.world.position(body);
    let shown = p.display(e).expect("bound body");
    assert!(
        sim.x > before.p.x + 0.3,
        "the correction moved the simulated body"
    );
    assert!(
        (shown.p.x - before.p.x).abs() < 1.0e-4,
        "the drawn pose has not popped yet"
    );
    p.advance_presentation(1.0);
    assert_eq!(p.display(e).expect("bound body").p.x.to_bits(), sim.x.to_bits());

    let stats = p.stats();
    assert_eq!(stats.window_ticks, 32);
    assert_eq!(stats.core.reconciles, 1);
    assert_eq!(stats.core.resims, 1);
    assert_eq!(stats.core.resim_ticks_total, 6);
    assert!(stats.max_error_last > 0.49 && stats.max_error_last < 0.51);
    assert_eq!(stats.smoothing.total_snaps, 0);
}

#[test]
fn inject_errors_are_coded() {
    let (mut p, entities) = prediction();
    // A fresh ECS world hands out the same ids as the one `prediction()` bound, so skip past them.
    let mut ecs = regia_ecs::prelude::World::new();
    for _ in 0..entities.len() {
        ecs.spawn_empty();
    }
    let stranger = ecs.spawn_empty().id();
    assert!(!entities.contains(&stranger));
    for _ in 0..40 {
        p.step(&[]).expect("fixed step");
    }
    let err = p
        .inject_error(stranger, 0, Vec3::ZERO)
        .expect_err("invalid binding or tick");
    assert_eq!(err.code(), "unbound_entity");
    let err = p
        .inject_error(entities[0], 39, Vec3::ZERO)
        .expect_err("invalid binding or tick");
    assert_eq!(err.code(), "no_recorded_state");
}

#[test]
fn tiered_facade_snaps_mid_without_rewind_and_scales_blend() {
    use regia_physics::prediction::{PredictionTier, TieredPredictionConfig};

    let mut core = World::new(WorldDef {
        substeps: 4,
        ..WorldDef::default()
    });
    core.create_body(&BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
    ))
    .expect("tiered body");
    let near_body = core
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(0.0, 2.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
        ))
        .expect("tiered body");
    let mid_body = core
        .create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(50.0, 2.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4)),
        ))
        .expect("tiered body");

    let mut p = PhysicsPrediction::new(
        PredictionBackend::PhysCore,
        core,
        PredictionSettings::default(),
        SmoothingSettings::default(),
    )
    .expect("tiered predictor");
    let mut ecs = regia_ecs::prelude::World::new();
    let near_ent = ecs.spawn_empty().id();
    let mid_ent = ecs.spawn_empty().id();
    p.bind(near_ent, near_body).expect("bind entity");
    p.bind(mid_ent, mid_body).expect("bind entity");
    p.set_focus_entities(&[near_ent]).expect("bind entity");
    p.set_tiered_config(TieredPredictionConfig {
        enabled: true,
        near_radius_m: 30.0,
        mid_radius_m: 100.0,
        mid_blend_scale: 2.0,
        ..TieredPredictionConfig::default()
    })
    .expect("valid tier settings");

    for _ in 0..20 {
        p.step(&[]).expect("fixed step");
    }
    p.classify_tiers();
    assert_eq!(p.entity_tier(near_ent), Some(PredictionTier::Near));
    assert_eq!(p.entity_tier(mid_ent), Some(PredictionTier::Mid));

    let before = p.display(mid_ent).expect("bound body");
    let report = p
        .inject_error(mid_ent, 5, Vec3::new(0.4, 0.0, 0.0))
        .expect("reconcile");
    assert!(matches!(
        report,
        ReconcileReport::Tiered {
            from_tick: None,
            near_ticks: 0,
            mid_snapped: 1,
            ..
        }
    ));
    // With default blend 0.15 s * mid_blend_scale 2.0 = 0.30 s, advancing 0.15 s closes half the error.
    let sim = p.world.position(mid_body);
    p.advance_presentation(0.15);
    let mid_disp = p.display(mid_ent).expect("bound body");
    let expected_x = sim.x - 0.5 * (sim.x - before.p.x);
    assert!(
        (mid_disp.p.x - expected_x).abs() < 1e-3,
        "mid_blend_scale 2.0 should take 0.30 s total: got {} expected {}",
        mid_disp.p.x,
        expected_x
    );
}
