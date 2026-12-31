// SPDX-License-Identifier: MPL-2.0
//! One liquid load per body, including on replay and when the owner changes (spec 87 § 5).
#![cfg(feature = "client")]

use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_framework::aircraft::AeroShellPlugin;
use regia_framework::buoyancy::BuoyancyPlugin;
use regia_framework::fluid_water::FluidWaterConfig;
use regia_physics::aero::fluid::{FluidSample, FluidStepInput};
use regia_physics::aero::shell_body::{AeroShellBody, AeroShellState};
use regia_physics::{
    Collider, ColliderShape, ExternalForce, PhysicsPlugin, PhysicsPose, PhysicsWorld, RigidBody, Velocity,
};
use regia_scene::Transform;
use regia_terrain::water_body::plugin::advance_water_clock;
use regia_terrain::water_body::{
    ExactHullFloater, Floater, FloaterState, HullFloater, HullFloaterState, HullMesh, Swell, SwellWave,
    WakeField, WakeTrail, WaterBody, WaterClock, WaterLook,
};

const HALF: Vec3 = Vec3::new(0.75, 0.25, 1.0);

fn lake() -> WaterBody {
    WaterBody::plane([0.0; 3], [100.0; 2], WaterLook::lake())
}

fn swell() -> WaterBody {
    let mut lake = lake();
    lake.swell = Some(Swell {
        waves: vec![SwellWave {
            wavelength: 60.0,
            height: 0.4,
            direction: [1.0, 0.0],
            steepness: 0.0,
            phase: 0.0,
        }],
        ..Swell::default()
    });
    lake
}

fn app() -> App {
    let mut app = App::new();
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )))
    .insert_resource(fixed)
    .init_resource::<WaterClock>()
    .add_systems(FixedUpdate, advance_water_clock)
    .add_plugins((PhysicsPlugin, BuoyancyPlugin, AeroShellPlugin));
    app
}

fn spawn(app: &mut App, x: f32) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(x, 0.04, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Box { half_extents: HALF },
                density: 500.0,
                ..Collider::default()
            },
            Velocity::default(),
            AeroShellBody::default(),
        ))
        .id()
}

fn exact() -> ExactHullFloater {
    let mut hull = ExactHullFloater::cuboid(HALF.to_array());
    hull.linear_drag = 12_000.0;
    hull.angular_drag = 3000.0;
    hull
}

fn multi() -> HullFloater {
    HullFloater::new(vec![HullMesh::box_centered(HALF.to_array()).expect("valid box")])
}

fn sphere() -> Floater {
    let mut floater = Floater::box_points(HALF.to_array(), [3, 2, 4]);
    floater.linear_drag = 12_000.0;
    floater.angular_drag = 3000.0;
    floater
}

fn pose(app: &App, body: Entity) -> &PhysicsPose {
    app.world().get::<PhysicsPose>(body).expect("stepped body")
}

fn history(floater: impl Component, shell_water: bool) -> Vec<u32> {
    let mut app = app();
    app.world_mut().spawn(swell());
    if !shell_water {
        // Control: keep all air loads while the floater reads the real moving surface.
        app.insert_resource(FluidWaterConfig { density: 0.0 });
    }
    let body = spawn(&mut app, 1.5);
    app.world_mut().entity_mut(body).insert(floater);
    let mut bits = Vec::new();
    for _ in 0..120 {
        app.update();
        let Some(force) = app.world().get::<ExternalForce>(body) else {
            continue;
        };
        let pose = pose(&app, body);
        bits.extend(pose.translation.to_array().map(f32::to_bits));
        bits.extend(pose.rotation.to_array().map(f32::to_bits));
        bits.extend(force.force.to_array().map(f32::to_bits));
        bits.extend(force.torque.to_array().map(f32::to_bits));
    }
    assert!(bits.len() >= 100 * 13, "the floater must run and stay wet");
    bits
}

fn same_trace<T: Component>(make: impl Fn() -> T) {
    let reference = history(make(), false);
    let live = history(make(), true);
    assert_eq!(live.len(), reference.len());
    for (i, (a, b)) in live.iter().zip(&reference).enumerate() {
        assert_eq!(a, b, "step {}, channel {}", i / 13, i % 13);
    }
}

#[test]
fn sphere_floater_bits_unchanged() {
    same_trace(sphere);
}

#[test]
fn hull_floater_bits_unchanged() {
    same_trace(multi);
    same_trace(exact);
}

#[test]
fn component_changes_release_the_previous_bridge_but_keep_host_forces() {
    use regia_framework::buoyancy::{BuoyancyOwner, buoyancy_owner};
    let mut app = app();
    app.world_mut().spawn(lake());
    let id = spawn(&mut app, 0.0);
    app.world_mut().entity_mut(id).insert(multi());
    for _ in 0..5 {
        app.update();
    }
    let check = |app: &App, expected| {
        let choice = buoyancy_owner(app.world(), id);
        assert_eq!(choice.owner, Some(expected));
        assert_eq!(choice.problem, Some("multiple_buoyancy_models"));
    };
    check(&app, BuoyancyOwner::Hull);
    assert!(app.world().get::<HullFloaterState>(id).is_some());
    app.world_mut().entity_mut(id).insert(sphere());
    app.update();
    check(&app, BuoyancyOwner::Sphere);
    assert!(app.world().get::<HullFloaterState>(id).is_none());
    assert!(app.world().get::<FloaterState>(id).is_some());
    app.world_mut().entity_mut(id).insert(exact());
    app.update();
    check(&app, BuoyancyOwner::ExactHull);
    let host = ExternalForce {
        force: Vec3::X * 55.0,
        torque: Vec3::Z,
    };
    app.world_mut()
        .entity_mut(id)
        .remove::<(ExactHullFloater, Floater, HullFloater)>()
        .insert(host.clone());
    app.update();
    let choice = buoyancy_owner(app.world(), id);
    assert_eq!(choice.owner, Some(BuoyancyOwner::Shell));
    assert_eq!(choice.problem, None);
    assert!(app.world().get::<FloaterState>(id).is_none());
    assert_eq!(app.world().get::<ExternalForce>(id), Some(&host));
}

#[test]
fn a_recorded_batch_is_suppressed_even_without_a_world_surface() {
    let mut app = app();
    let id = spawn(&mut app, 0.0);
    for _ in 0..3 {
        app.update();
    }
    let count = app
        .world()
        .get::<AeroShellState>(id)
        .expect("state")
        .model()
        .expect("scan")
        .shell()
        .patches()
        .len();
    let batch = vec![FluidSample::fresh_water(0.0); count];
    app.world_mut()
        .resource_mut::<FluidStepInput>()
        .set_entity_samples(id, &batch);
    app.world_mut().entity_mut(id).insert(sphere());
    app.update();
    assert!(!app.world().resource::<FluidStepInput>().is_active());
    app.world_mut().entity_mut(id).remove::<Floater>();
    app.update();
    assert_eq!(
        app.world().resource::<FluidStepInput>().entity_samples(id),
        Some(batch.as_slice())
    );
}

#[test]
fn body_with_two_models_gets_one_force() {
    let mut app = app();
    app.world_mut().spawn(lake());
    let body = spawn(&mut app, 0.0);
    app.world_mut().entity_mut(body).insert(exact());
    for _ in 0..5 {
        app.update();
    }
    let state = app.world().get::<FloaterState>(body).expect("hull");
    let force = app.world().get::<ExternalForce>(body).expect("wet");
    assert_eq!(force.force.to_array(), state.forces.force);
    assert!(force.force.y > 5000.0);
    let shell = app.world().get::<AeroShellState>(body).expect("air shell");
    assert_eq!(shell.report().expect("loads").hydrostatic.force, Vec3::ZERO);
    assert!(
        app.world()
            .resource::<FluidStepInput>()
            .entity_samples(body)
            .is_none()
    );

    // Explicit samples take priority over the world, but not over the floater.
    let count = shell.model().expect("model").shell().patches().len();
    let samples = vec![FluidSample::sea_water(0.1); count];
    app.world_mut()
        .resource_mut::<FluidStepInput>()
        .set_entity_samples(body, &samples);
    app.update();
    assert!(
        app.world()
            .resource::<FluidStepInput>()
            .entity_samples(body)
            .is_none()
    );
    app.world_mut().entity_mut(body).remove::<ExactHullFloater>();
    app.update();
    assert!(app.world().get::<ExternalForce>(body).is_none());
    assert!(app.world().get::<FloaterState>(body).is_none());
    assert_eq!(
        app.world().resource::<FluidStepInput>().entity_samples(body),
        Some(samples.as_slice())
    );
    assert!(
        app.world()
            .get::<AeroShellState>(body)
            .expect("shell")
            .report()
            .expect("wet")
            .hydrostatic
            .force
            .y
            > 5000.0
    );
}

#[test]
fn shell_box_floats_at_the_hull_waterline() {
    let mut app = app();
    app.world_mut().spawn(lake());
    let hull = spawn(&mut app, -3.0);
    app.world_mut().entity_mut(hull).insert(exact());
    let shell = spawn(&mut app, 3.0);
    for _ in 0..600 {
        app.update();
    }
    let a = pose(&app, hull).translation.y;
    let b = pose(&app, shell).translation.y;
    eprintln!("box centers at rest: hull {a} m, shell {b} m");
    assert!(a.abs() < 0.001, "half-density hull at {a}");
    assert!((a - b).abs() < 0.01 * (2.0 * HALF.y), "{a} vs {b}");
}

#[test]
fn shell_floater_follows_a_wave() {
    let mut app = app();
    let lake = swell();
    app.world_mut().spawn(lake.clone());
    let body = spawn(&mut app, 0.0);
    app.world_mut().entity_mut(body).insert(sphere());
    for _ in 0..10 {
        app.update();
    }
    app.world_mut().entity_mut(body).remove::<Floater>();
    let mut cross = 0.0;
    let mut surface_sq = 0.0;
    let mut body_sq = 0.0;
    let mut max_error = 0.0_f32;
    for i in 0..960 {
        app.update();
        if i < 180 {
            continue;
        }
        let p = pose(&app, body).translation;
        let water = lake
            .surface(p.x, p.z, app.world().resource::<WaterClock>())
            .expect("wave");
        cross += water.height * p.y;
        surface_sq += water.height * water.height;
        body_sq += p.y * p.y;
        max_error = max_error.max((p.y - water.height).abs());
    }
    let correlation = cross / (surface_sq * body_sq).sqrt();
    let gain = (body_sq / surface_sq).sqrt();
    eprintln!("wave correlation {correlation}, RMS gain {gain}, maximum height error {max_error} m");
    assert!(surface_sq > 10.0 && correlation > 0.95);
    assert!((0.85..1.15).contains(&gain) && max_error < 0.075);
}

#[test]
fn mixed_floater_scene_rollback_is_bit_equal() {
    replay_mixed_scene(None);
}

#[test]
fn shell_rollback_retains_the_hosts_force_and_torque() {
    replay_mixed_scene(Some(ExternalForce {
        force: Vec3::new(-16.0, 37.0, 8.0),
        torque: Vec3::new(3.0, 2.0, -1.0),
    }));
}

fn replay_mixed_scene(push: Option<ExternalForce>) {
    let mut app = app();
    app.world_mut().spawn(swell());
    let bodies = [-6.0, -2.0, 2.0, 6.0].map(|x| spawn(&mut app, x));
    let [ball, hull, old, shell] = bodies;
    if let Some(force) = push {
        app.world_mut().entity_mut(shell).insert(force);
    }
    app.world_mut()
        .entity_mut(ball)
        .insert(sphere())
        .remove::<AeroShellBody>();
    app.world_mut()
        .entity_mut(hull)
        .insert(exact())
        .remove::<AeroShellBody>();
    app.world_mut()
        .entity_mut(old)
        .insert(multi())
        .remove::<AeroShellBody>();
    for _ in 0..32 {
        app.update();
    }
    let world = app.world();
    let backend = world
        .resource::<PhysicsWorld>()
        .save_backend_state()
        .expect("checkpoint");
    let clock = *world.resource::<WaterClock>();
    let wake = world.resource::<WakeField>().clone();
    let forces = [ball, hull, old].map(|e| world.get::<ExternalForce>(e).expect("wet").clone());
    let floaters = [ball, hull].map(|e| *world.get::<FloaterState>(e).expect("state"));
    let trails = [ball, hull].map(|e| *world.get::<WakeTrail>(e).expect("wet trail"));
    let old_state = *world.get::<HullFloaterState>(old).expect("multi");
    let snapshot = world.get::<AeroShellState>(shell).expect("shell").snapshot();
    let saved_report = world
        .get::<AeroShellState>(shell)
        .expect("shell")
        .report()
        .expect("report");
    let run = |app: &mut App| {
        let mut result = Vec::new();
        for _ in 0..60 {
            app.update();
            let w = app.world();
            let mut frame = Vec::new();
            for e in bodies {
                let pose = pose(app, e);
                frame.extend(pose.translation.to_array().map(f32::to_bits));
                frame.extend(pose.rotation.to_array().map(f32::to_bits));
                let v = w.get::<Velocity>(e).expect("velocity");
                frame.extend(v.linear.to_array().map(f32::to_bits));
                frame.extend(v.angular.to_array().map(f32::to_bits));
            }
            result.push((
                frame,
                w.resource::<FluidStepInput>().digest(),
                w.resource::<PhysicsWorld>().backend_state_hash(),
            ));
        }
        result
    };
    let first = run(&mut app);
    let w = app.world_mut();
    w.resource_mut::<PhysicsWorld>()
        .restore_backend_state(&backend)
        .expect("restore");
    w.insert_resource(clock);
    w.insert_resource(wake);
    for (e, f) in [ball, hull, old].into_iter().zip(forces) {
        w.entity_mut(e).insert(f);
    }
    for ((e, state), trail) in [ball, hull].into_iter().zip(floaters).zip(trails) {
        w.entity_mut(e).insert((state, trail));
    }
    w.entity_mut(old).insert(old_state);
    let mut state = w.get_mut::<AeroShellState>(shell).expect("shell");
    state.restore(&snapshot);
    assert_eq!(
        state.report().expect("restored report").hydrostatic,
        saved_report.hydrostatic
    );
    let second = run(&mut app);
    for (tick, (a, b)) in first.iter().zip(&second).enumerate() {
        assert_eq!(a, b, "replay offset {tick}");
    }
}

#[test]
fn swash_and_rotated_current_reach_the_shared_query() {
    use regia_framework::fluid_water::swash_water_patch;
    use regia_terrain::water_body::{AnalyticBed, SwashConfig, SwashSim};
    let config = SwashConfig {
        strip_size: [12.0; 2],
        cell_size: 1.0,
        yaw: std::f32::consts::FRAC_PI_2,
        ..SwashConfig::default()
    };
    let mut sim = SwashSim::new(config, &AnalyticBed::new(|_, _| -1.0)).expect("strip");
    let size = sim.grid_size();
    sim.state_mut().fill([0.0; 4]);
    assert!(swash_water_patch(&sim, [0; 2], size).expect("dry").is_none());
    sim.state_mut().fill([1.125, 0.8, 0.0, -1.0]);
    let water = swash_water_patch(&sim, [0; 2], size)
        .expect("valid")
        .expect("wet");
    let reference = water.surface(0.0, 0.0, &WaterClock::default()).expect("water");
    assert!((reference.height - 0.125).abs() < 1.0e-6);
    assert!((reference.velocity[2] - 0.8).abs() < 1.0e-6);
    let mut app = app();
    app.world_mut().spawn(water);
    let shell = spawn(&mut app, -2.0);
    let hull = spawn(&mut app, 2.0);
    app.world_mut().entity_mut(hull).insert(exact());
    for _ in 0..4 {
        app.update();
    }
    let patches = app
        .world()
        .resource::<FluidStepInput>()
        .entity_samples(shell)
        .expect("sampled");
    assert!(!patches.is_empty());
    for p in patches {
        assert!((p.surface_height - reference.height).abs() < 1.0e-6);
        assert!((p.flow_velocity.z - reference.velocity[2]).abs() < 1.0e-6);
    }
    assert!(app.world().get::<FloaterState>(hull).expect("hull").forces.force[2] > 0.0);
}

#[test]
fn an_aircraft_chassis_can_hand_off_between_a_floater_and_its_shell() {
    use regia_core::math::Quat;
    use regia_framework::aircraft::AircraftPlugin;
    use regia_physics::aero::shell_body::LoadSource;
    use regia_physics::aero::{AircraftController, spawn_aircraft, trainer};
    let mut app = app();
    app.add_plugins(AircraftPlugin);
    app.world_mut().spawn(lake());
    let mut config = trainer();
    config.shell.source = LoadSource::Shell;
    let id = spawn_aircraft(
        app.world_mut(),
        config,
        Vec3::ZERO,
        Quat::IDENTITY,
        Vec3::NEG_Z * 5.0,
    )
    .expect("shell trainer");
    app.world_mut().entity_mut(id).insert(exact());
    for _ in 0..12 {
        app.update();
    }
    assert!(app.world().get::<FloaterState>(id).expect("wet").forces.force[1] > 0.0);
    assert!(
        app.world()
            .resource::<FluidStepInput>()
            .entity_samples(id)
            .is_none()
    );
    let report = |app: &App| {
        app.world()
            .get::<AircraftController>(id)
            .expect("aircraft")
            .aircraft
            .shell_report()
            .expect("loads")
    };
    assert_eq!(report(&app).hydrostatic.force, Vec3::ZERO);
    app.world_mut().entity_mut(id).remove::<ExactHullFloater>();
    app.update();
    assert!(app.world().get::<ExternalForce>(id).is_none());
    assert!(report(&app).hydrostatic.force.y > 0.0);
}
