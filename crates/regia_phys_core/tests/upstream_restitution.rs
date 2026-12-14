// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// test/test_restitution.c, MIT licence.
//! Box3D's restitution battery, run against the port with upstream's scenes, step counts and
//! tolerances.
//!
//! Every scenario except the head-on pair stands on upstream's box ground (`b3MakeBoxHull(40, 1, 40)`)
//! or drops a box, so those wait for hull shapes in the world.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use regia_phys_core::narrow::Sphere;
use regia_phys_core::{BodyDef, BodyType, Shape, ShapeDef, Vec3, World, WorldDef};

const TIME_STEP: f32 = 1.0 / 60.0;

/// Upstream's shared impact speed, well above the default restitution threshold.
const IMPACT_SPEED: f32 = 5.0;

/// `MakeWorld`: default settings, the given gravity, sleep off.
fn make_world(gravity_y: f32) -> World {
    World::new(WorldDef {
        gravity: Vec3::new(0.0, gravity_y, 0.0),
        enable_sleep: false,
        ..WorldDef::default()
    })
}

/// `MeasureHeadOn`: two free spheres of radius 0.5 closing head on with no gravity. Returns the
/// coefficient (relative separating speed over closing speed) and the momentum drift per unit mass.
fn measure_head_on(restitution: f32, density_b: f32) -> (f32, f32) {
    let mut world = make_world(0.0);

    let sphere = Shape::Sphere(Sphere {
        center: Vec3::ZERO,
        radius: 0.5,
    });
    let mut shape = ShapeDef::new(sphere);
    shape.density = 1.0;
    shape.material.friction = 0.0;
    shape.material.restitution = restitution;

    let mut def = BodyDef::new(BodyType::Dynamic, Vec3::new(-1.0, 0.0, 0.0), shape);
    def.linear_velocity = Vec3::new(0.5 * IMPACT_SPEED, 0.0, 0.0);
    let id_a = world.create_body(&def).unwrap();

    def.position = Vec3::new(1.0, 0.0, 0.0);
    def.linear_velocity = Vec3::new(-0.5 * IMPACT_SPEED, 0.0, 0.0);
    def.shape.density = density_b;
    let id_b = world.create_body(&def).unwrap();

    let mass_a = world.mass(id_a);
    let mass_b = world.mass(id_b);
    let momentum0 = mass_a * world.linear_velocity(id_a).x + mass_b * world.linear_velocity(id_b).x;

    for _ in 0..120 {
        world.step(TIME_STEP);
    }

    let va = world.linear_velocity(id_a).x;
    let vb = world.linear_velocity(id_b).x;
    let momentum1 = mass_a * va + mass_b * vb;

    let momentum_error = (momentum1 - momentum0) / (mass_a + mass_b);
    ((vb - va) / IMPACT_SPEED, momentum_error)
}

/// `HeadOnTest`: the coefficient is within 0.02 of the requested restitution for every density
/// ratio, and momentum drifts by at most 1e-4 per unit mass.
#[test]
fn head_on() {
    const RESTITUTIONS: [f32; 5] = [0.0, 0.25, 0.5, 0.75, 1.0];
    const DENSITIES: [f32; 3] = [1.0, 10.0, 100.0];
    const TOLERANCE: f32 = 0.02;

    let mut failures = Vec::new();
    for density in DENSITIES {
        let mut worst_momentum = 0.0f32;
        for e in RESTITUTIONS {
            let (measured, momentum_error) = measure_head_on(e, density);
            let error = (measured - e).abs();
            if error > TOLERANCE {
                failures.push(format!("density {density} e {e}: measured {measured}"));
            }
            if momentum_error.abs() > worst_momentum.abs() {
                worst_momentum = momentum_error;
            }
        }
        if worst_momentum.abs() > 1.0e-4 {
            failures.push(format!("density {density}: momentum drift {worst_momentum:e}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The scenarios that need upstream's box ground or a box body.
#[test]
#[ignore = "needs hull shapes in the world (S2 narrowphase via integration 1): upstream's ground is b3MakeBoxHull(40, 1, 40)"]
fn ground_scenarios_need_hull_shapes() {
    // PhaseTest, SupportedTest, FlatLandingTest, SpinTest, DropTest, SingleBoxTest, ThresholdTest,
    // RestingTest, NormalVelocityTest, OvershootTest, EnergyTest, ImpulseTest and WorkerParityTest
    // all build upstream's box ground or a box body.
    panic!("hull shapes are not in the world yet");
}
