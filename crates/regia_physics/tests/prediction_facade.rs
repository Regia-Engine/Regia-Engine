// SPDX-License-Identifier: MPL-2.0
//! Tests for the `regia_physics::prediction` facade (ADR-14720): rapier is refused with
//! `unsupported_backend`, entity bindings drive the core predictor, an injected error past threshold
//! re-simulates and hands the correction to the smoother, and the stats add up.

#![allow(clippy::unwrap_used, clippy::expect_used)]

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
        .unwrap();
    let mut ids = Vec::new();
    for k in 0..4 {
        let shape = ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.4));
        let id = world
            .create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(k as f32 * 1.5, 2.0 + k as f32, 0.0),
                shape,
            ))
            .unwrap();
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
    .unwrap();
    let mut ecs = regia_ecs::prelude::World::new();
    let entities: Vec<Entity> = ids
        .iter()
        .map(|&id| {
            let e = ecs.spawn_empty().id();
            p.bind(e, id).unwrap();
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
    .unwrap();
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
    let body = p.body_of(entities[0]).unwrap();
    assert_eq!(p.entity_of(body), Some(entities[0]));
    let err = p.bind(entities[1], body).unwrap_err();
    assert_eq!(err.code(), "body_already_bound");
    assert_eq!(p.unbind(entities[0]), Some(body));
    assert!(p.body_of(entities[0]).is_none());
    assert_eq!(p.predictor().tracked().len(), 4);
}

#[test]
fn injected_error_resimulates_and_smooths() {
    let (mut p, entities) = prediction();
    for _ in 0..40 {
        p.step(&[]).unwrap();
    }
    let e = entities[2];
    let before = p.display(e).unwrap();
    let report = p.inject_error(e, 6, Vec3::new(0.5, 0.0, 0.0)).unwrap();
    match report {
        ReconcileReport::Resimulated { from_tick, ticks, .. } => {
            assert_eq!(from_tick, 34);
            assert_eq!(ticks, 6);
        }
        other => panic!("expected a re-simulation, got {other:?}"),
    }
    let body = p.body_of(e).unwrap();
    let sim = p.world.position(body);
    let shown = p.display(e).unwrap();
    assert!(
        sim.x > before.p.x + 0.3,
        "the correction moved the simulated body"
    );
    assert!(
        (shown.p.x - before.p.x).abs() < 1.0e-4,
        "the drawn pose has not popped yet"
    );
    p.advance_presentation(1.0);
    assert_eq!(p.display(e).unwrap().p.x.to_bits(), sim.x.to_bits());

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
        p.step(&[]).unwrap();
    }
    let err = p.inject_error(stranger, 0, Vec3::ZERO).unwrap_err();
    assert_eq!(err.code(), "unbound_entity");
    let err = p.inject_error(entities[0], 39, Vec3::ZERO).unwrap_err();
    assert_eq!(err.code(), "no_recorded_state");
}
