// SPDX-License-Identifier: MPL-2.0
//! Spec 141 § 10.3 (ADR-11116): a storm break's subtree becomes a debris body through the
//! destruction system, with the subtree's cooked mass and the plant's velocity.
#![cfg(feature = "client")]

use regia_framework::foliage_breaks::{debris_asset, spawn_break_debris};
use regia_physics::destruction::{
    Authority, DestructiblePose, DestructionPhysics, DestructionWorld, add_fixed_box, step_standalone,
};
use regia_physics::world::PhysicsWorld;
use regia_render::foliage_dynamics::PlantDynamics;
use regia_render::foliage_dynamics::weather::{PlantBreaks, flaw_factor};

/// The blessed `.plantdyn.bin` v1 corpus fixture (a cooked plant).
fn corpus_plant() -> PlantDynamics {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../regia_agent/tests/fixtures/format-corpus/plantdyn-bin/v1.bin");
    let bytes = std::fs::read(&path).expect("the plantdyn-bin corpus fixture");
    PlantDynamics::from_bytes(&bytes).expect("a valid cooked plant")
}

/// Spec 141 § 14 Weather (`storm_breaks_are_deterministic`, the physics half): the broken
/// subtree exists as a dynamic debris body whose mass is the subtree's cooked mass, starting
/// with the plant's velocity, and it falls.
#[test]
fn break_debris_is_a_body_with_the_cooked_mass() {
    let model = corpus_plant();
    assert!(model.bones.len() >= 2, "the fixture has a subtree to break");
    // The highest-index bone with a parent: a leaf of the hierarchy, then its parent's subtree.
    let bone = (1..model.bones.len())
        .rev()
        .find(|b| model.bones[*b].parent != u16::MAX)
        .expect("a child bone");
    let bone = usize::from(model.bones[bone].parent)
        .max(1)
        .min(model.bones.len() - 1);
    let mut breaks = PlantBreaks::new(&model, flaw_factor(7, 9));
    let debris = breaks.force_break(&model, bone, 120).expect("break");
    let cooked: f32 = debris
        .bones
        .iter()
        .map(|b| model.bones[usize::from(*b)].mass_kg)
        .sum();
    assert!((debris.mass_kg - cooked).abs() <= 1e-5 * cooked.max(1.0));
    assert!(breaks.hidden[bone] && debris.bones.iter().all(|b| breaks.hidden[usize::from(*b)]));
    assert!(
        breaks.force_break(&model, bone, 121).is_none(),
        "a hidden bone does not break twice"
    );

    let asset = debris_asset(&debris, "test_debris").expect("asset");
    assert_eq!(asset.chunks.len(), 1);
    assert!(!asset.chunks[0].support);
    assert_eq!(asset.chunks[0].mass, debris.mass_kg);

    let mut world = DestructionWorld::new(Authority::Server);
    let mut bridge = DestructionPhysics::default();
    let mut physics = PhysicsWorld::default();
    add_fixed_box(&mut physics, [0.0, -0.5, 0.0], [50.0, 0.5, 50.0]);
    let pose = DestructiblePose::at([3.0, 10.0, -2.0]);
    let velocity = [2.0, 0.0, 0.5];
    let id =
        spawn_break_debris(&mut world, &mut bridge, &mut physics, &debris, pose, velocity, 5).expect("spawn");
    assert!(
        bridge.is_free_body(id),
        "a dynamic debris body from its first tick"
    );
    let handle = bridge.intact_body(id).expect("body");
    let body = physics.body_snapshot(handle).expect("body");
    let mass = body.mass;
    println!(
        "debris: bones {:?}, cooked {cooked:.4} kg, body {mass:.4} kg",
        debris.bones
    );
    assert!(
        (mass - cooked).abs() <= 1e-3 * cooked.max(1e-3),
        "body mass {mass} vs cooked {cooked}"
    );
    let v = body.linear_velocity;
    assert!((v.x - velocity[0]).abs() < 1e-5 && (v.z - velocity[2]).abs() < 1e-5);
    let y0 = body.translation.y;
    for _ in 0..30 {
        step_standalone(&mut physics, 1.0 / 60.0, [0.0, -9.81, 0.0]);
    }
    let y1 = physics.body_pose(handle).expect("body").0.y;
    assert!(y1 < y0 - 0.5, "it falls: {y0} -> {y1}");
    // Two worlds that spawn the same break agree on the id (replication by call order).
    let mut other = DestructionWorld::new(Authority::Server);
    let mut other_bridge = DestructionPhysics::default();
    let mut other_physics = PhysicsWorld::default();
    let again = spawn_break_debris(
        &mut other,
        &mut other_bridge,
        &mut other_physics,
        &debris,
        pose,
        velocity,
        5,
    )
    .expect("spawn");
    assert_eq!(id, again);
}

/// The plugin path: an agent break in a running app becomes a debris body in the `Destruction`
/// world on the same frame, with the cooked mass; with no destruction resource it is counted as
/// skipped.
#[test]
fn foliage_weather_plugin_spawns_the_debris() {
    use std::sync::Arc;

    use regia_app::prelude::*;
    use regia_framework::foliage_breaks::{FoliageWeatherPlugin, FoliageWeatherTotals};
    use regia_physics::destruction::Destruction;
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_render::foliage_dynamics::{FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel};
    use regia_scene::Transform;
    use regia_scene::propagate::propagate_transforms;

    for with_destruction in [true, false] {
        let model = corpus_plant();
        let bone = model.bones.len() - 1;
        let cooked = model.bones[bone].mass_kg;
        let mut app = App::new();
        app.add_systems(PostUpdate, propagate_transforms);
        app.add_plugins((FoliageDynamicsPlugin, FoliageWeatherPlugin));
        regia_app::enable_fixed_step(&mut app, 60.0);
        if with_destruction {
            app.insert_resource(Destruction::new(Authority::Server));
            app.insert_resource(PhysicsWorld::default());
        }
        app.world_mut()
            .spawn((Transform::default(), regia_render::Camera::default()));
        let plant = app
            .world_mut()
            .spawn((
                Transform::from_translation(regia_core::math::Vec3::new(0.0, 0.0, -4.0)),
                FoliageDynamics::default(),
                FoliagePlantModel(Arc::new(model)),
            ))
            .id();
        for _ in 0..3 {
            app.update();
        }
        app.world_mut()
            .resource_mut::<FoliageDynamicsRuntime>()
            .break_bone(plant, bone as u16, 3, ([0.0, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0]))
            .expect("break");
        app.update();
        let totals = *app.world().resource::<FoliageWeatherTotals>();
        if with_destruction {
            assert_eq!(totals.debris, 1, "{totals:?}");
            let d = app.world().resource::<Destruction>();
            let (id, inst) = d.world.instances().next().expect("the debris destructible");
            assert!((inst.asset().chunks[0].mass - cooked).abs() < 1e-5);
            assert!(d.physics.is_free_body(id));
        } else {
            assert_eq!((totals.debris, totals.debris_skipped), (0, 1));
        }
    }
}

/// A forced break of the root bone in a fresh app, with the plant at `x`: the events of the frame
/// and the plant entity.
fn forced_trunk_break(
    x: f32,
) -> (
    Vec<regia_framework::foliage_breaks::FoliageFractureEvent>,
    regia_app::prelude::Entity,
) {
    use std::sync::Arc;

    use regia_app::prelude::*;
    use regia_framework::foliage_breaks::{FoliageFractureLog, FoliageWeatherPlugin};
    use regia_render::foliage_dynamics::system::FoliageDynamicsRuntime;
    use regia_render::foliage_dynamics::{FoliageDynamics, FoliageDynamicsPlugin, FoliagePlantModel};
    use regia_scene::Transform;
    use regia_scene::propagate::propagate_transforms;

    let mut app = App::new();
    app.add_systems(PostUpdate, propagate_transforms);
    app.add_plugins((FoliageDynamicsPlugin, FoliageWeatherPlugin));
    regia_app::enable_fixed_step(&mut app, 60.0);
    app.world_mut()
        .spawn((Transform::default(), regia_render::Camera::default()));
    let plant = app
        .world_mut()
        .spawn((
            Transform::from_translation(regia_core::math::Vec3::new(x, 0.0, -4.0)),
            FoliageDynamics::default(),
            FoliagePlantModel(Arc::new(corpus_plant())),
        ))
        .id();
    for _ in 0..3 {
        app.update();
    }
    assert!(app.world().resource::<FoliageFractureLog>().is_empty());
    app.world_mut()
        .resource_mut::<FoliageDynamicsRuntime>()
        .break_bone(plant, 0, 3, ([x, 0.0, -4.0], [0.0, 0.0, 0.0, 1.0]))
        .expect("break");
    for _ in 0..3 {
        app.update();
    }
    let log = app.world().resource::<FoliageFractureLog>();
    (log.latest(usize::MAX).cloned().collect(), plant)
}

/// ADR-16992: a forced trunk break sends one [`FoliageFractureEvent`] with the documented fields,
/// and the same plant, bone and tick give the same event.
///
/// [`FoliageFractureEvent`]: regia_framework::foliage_breaks::FoliageFractureEvent
#[test]
fn a_forced_trunk_break_sends_one_event_with_the_documented_fields() {
    let model = corpus_plant();
    let (events, plant) = forced_trunk_break(0.0);
    assert_eq!(events.len(), 1, "{events:?}");
    let event = &events[0];
    assert_eq!((event.entity, event.forest_instance), (Some(plant), None));
    assert_eq!((event.bone, event.is_trunk), (0, true));
    let pivot = model.bones[0].pivot;
    let wanted = [pivot[0], pivot[1], pivot[2] - 4.0];
    for (at, wanted) in event.position.iter().zip(wanted) {
        assert!((at - wanted).abs() < 1.0e-5, "{:?}", event.position);
    }
    assert_eq!(event.size_m, (2.0 * model.bones[0].radius_m).max(0.01));
    let mass: f32 = model.bones.iter().map(|b| b.mass_kg).sum();
    assert!(
        (event.mass_kg - mass).abs() <= 1.0e-4 * mass,
        "{} of {mass} kg",
        event.mass_kg
    );
    assert_eq!(event.species, model.preset);
    assert_eq!(
        event.direction,
        [0.0, 1.0, 0.0],
        "a forced break has no load direction"
    );
    assert_eq!(event.overload, 0.0, "a forced break has no overload");
    assert_eq!(event.tick, 3);

    let (again, _) = forced_trunk_break(0.0);
    assert_eq!(events, again, "the same seed gives the same event");
    let (other, _) = forced_trunk_break(1.0);
    assert_ne!(event.instance_key, other[0].instance_key);
    assert_ne!(event.seed, other[0].seed, "another plant gives another seed");
}
