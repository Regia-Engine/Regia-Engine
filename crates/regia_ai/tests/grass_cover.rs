// SPDX-License-Identifier: MPL-2.0
//! Grass as cover from sight (ADR-16717): an agent that sees a target in the open loses it in tall
//! grass, and nothing changes while the cover is off. Fixed steps only, no wall clock.

use regia_ai::perception_system::{
    GrassSight, Perceivable, Perceived, PerceptionPlugin, PerceptionSettings, PerceptionStats, Sense,
};
use regia_ai::{Blackboard, Perception};
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_physics::PhysicsPlugin;
use regia_scene::Transform;
use regia_scene::grass_cover::{GrassCoverClass, GrassCoverDesc, GrassCoverMap};

/// Where the grass starts: the map is bare for x below 0 and grown for x above it.
const OPEN: Vec3 = Vec3::new(-4.0, 0.0, -8.0);
const GRASS: Vec3 = Vec3::new(4.0, 0.0, -8.0);

/// A 64 m square of half-meter texels on flat ground at 0, grown on +X with blades of `height`.
fn field(height: [f32; 2], density: u8) -> GrassCoverMap {
    let side = 128;
    let texels = (0..side * side)
        .map(|i| [if i % side < side / 2 { 0 } else { density }, 128])
        .collect();
    GrassCoverMap::new(GrassCoverDesc {
        side: side as u32,
        origin: [0.0, 0.0],
        extent: [64.0, 64.0],
        ground: vec![0.0; side * side],
        classes: vec![GrassCoverClass {
            name: "tall".into(),
            blade_height: height,
            texels,
        }],
    })
    .expect("map")
}

fn tall() -> GrassCoverMap {
    field([1.8, 2.2], 255)
}

fn app(cover: Option<GrassCoverMap>, hide_distance_m: f32) -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, PerceptionPlugin));
    regia_app::enable_fixed_step(&mut app, 60.0);
    {
        let mut settings = app.world_mut().resource_mut::<PerceptionSettings>();
        settings.sight_interval_ticks = 1;
        settings.sight_checks_per_tick = 10_000;
    }
    app.insert_resource(GrassSight { hide_distance_m });
    if let Some(map) = cover {
        app.insert_resource(map);
    }
    app
}

fn step(app: &mut App, n: u64) {
    let goal = app.world().resource::<PerceptionStats>().tick + n;
    for _ in 0..(n + 2) * 64 {
        if app.world().resource::<PerceptionStats>().tick >= goal {
            return;
        }
        app.update();
    }
    panic!("perception did not reach tick {goal}");
}

fn spawn_agent(app: &mut App) -> Entity {
    app.world_mut()
        .spawn((
            Transform::default(),
            Perception {
                sight_radius: 20.0,
                sight_half_angle: 60f32.to_radians(),
                ..Perception::default()
            },
            Perceived {
                max_age_ticks: 10,
                ..Perceived::default()
            },
            Blackboard::default(),
        ))
        .id()
}

fn spawn_target(app: &mut App, position: Vec3) -> Entity {
    app.world_mut()
        .spawn((
            Transform::from_translation(position),
            Perceivable {
                team: 1,
                ..Perceivable::default()
            },
        ))
        .id()
}

fn walk_to(app: &mut App, entity: Entity, position: Vec3) {
    app.world_mut()
        .get_mut::<Transform>(entity)
        .expect("transform")
        .translation = position;
}

fn sees(app: &App, agent: Entity, target: Entity) -> bool {
    app.world()
        .get::<Perceived>(agent)
        .expect("perceived")
        .get(target, Sense::Sight)
        .is_some()
}

/// Steps until the target is seen, up to `most` steps.
fn steps_to_notice(app: &mut App, agent: Entity, target: Entity, most: u64) -> Option<u64> {
    (1..=most).find(|_| {
        step(app, 1);
        sees(app, agent, target)
    })
}

#[test]
fn a_target_seen_in_the_open_is_lost_in_tall_grass() {
    // With and without the detection meter, and with and without a physics world.
    for (threshold, physics) in [(0.0, false), (2.0, false), (0.0, true), (2.0, true)] {
        let mut app = app(Some(tall()), 3.0);
        if physics {
            app.add_plugins(PhysicsPlugin);
        }
        app.world_mut()
            .resource_mut::<PerceptionSettings>()
            .detection_threshold = threshold;
        let agent = spawn_agent(&mut app);
        let target = spawn_target(&mut app, OPEN);
        step(&mut app, 20);
        assert!(sees(&app, agent, target), "in the open, threshold {threshold}");

        walk_to(&mut app, target, GRASS);
        step(&mut app, 12);
        assert!(
            !sees(&app, agent, target),
            "the memory runs out in the grass, threshold {threshold}, physics {physics}"
        );
        step(&mut app, 60);
        assert!(!sees(&app, agent, target), "still hidden, threshold {threshold}");

        walk_to(&mut app, target, OPEN);
        step(&mut app, 20);
        assert!(
            sees(&app, agent, target),
            "back in the open, threshold {threshold}"
        );
    }
}

#[test]
fn the_cover_is_off_without_a_distance_or_a_map() {
    assert!(!GrassSight::default().is_on());
    for (map, distance) in [
        (Some(tall()), 0.0),
        (Some(tall()), -1.0),
        (Some(tall()), f32::NAN),
        (None, 3.0),
    ] {
        let mut app = app(map, distance);
        let agent = spawn_agent(&mut app);
        let target = spawn_target(&mut app, GRASS);
        step(&mut app, 40);
        assert!(sees(&app, agent, target), "distance {distance}");
    }
}

#[test]
fn short_or_cleared_grass_hides_nothing_and_thin_grass_only_delays() {
    // Blades shorter than the sight line.
    let mut short = app(Some(field([0.3, 0.7], 255)), 3.0);
    let agent = spawn_agent(&mut short);
    let target = spawn_target(&mut short, GRASS);
    step(&mut short, 2);
    assert!(sees(&short, agent, target), "short grass");

    // Thin grass lets part of each look through, so the meter fills later than in the open.
    let notice = |map: GrassCoverMap| {
        let mut app = app(Some(map), 6.0);
        app.world_mut()
            .resource_mut::<PerceptionSettings>()
            .detection_threshold = 2.0;
        let agent = spawn_agent(&mut app);
        let target = spawn_target(&mut app, GRASS);
        steps_to_notice(&mut app, agent, target, 200)
    };
    let open = notice(field([1.8, 2.2], 0)).expect("seen in the open");
    let thin = notice(field([1.8, 2.2], 96)).expect("seen through thin grass");
    assert!(thin > open, "{thin} steps through thin grass, {open} in the open");
    assert_eq!(notice(tall()), None);

    // A burnt patch between the agent and the target opens the view again.
    let mut app = app(Some(tall()), 3.0);
    let agent = spawn_agent(&mut app);
    let target = spawn_target(&mut app, GRASS);
    step(&mut app, 20);
    assert!(!sees(&app, agent, target));
    app.world_mut()
        .resource_mut::<GrassCoverMap>()
        .scale_density(2.0, -4.0, 12.0, 0.0);
    step(&mut app, 2);
    assert!(sees(&app, agent, target), "over the burnt patch");
}

/// What every agent knows after each of 240 steps, as one number, for targets that wander through
/// thin and thick grass.
fn run_digest(hide_distance_m: f32) -> u64 {
    let mut map = tall();
    map.scale_density(8.0, -8.0, 5.0, 0.35);
    let mut app = app(Some(map), hide_distance_m);
    app.world_mut()
        .resource_mut::<PerceptionSettings>()
        .detection_threshold = 1.5;
    let agents = [spawn_agent(&mut app), spawn_agent(&mut app)];
    walk_to(&mut app, agents[1], Vec3::new(6.0, 0.0, 4.0));
    let targets: Vec<Entity> = (0..6u8)
        .map(|i| spawn_target(&mut app, Vec3::new(f32::from(i) * 2.0 - 5.0, 0.0, -9.0)))
        .collect();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut fold = |bits: u32| hash = (hash ^ u64::from(bits)).wrapping_mul(0x0000_0100_0000_01b3);
    for tick in 0..240u16 {
        for (i, target) in (0u16..).zip(&targets) {
            // A saw-tooth walk of exact quarter meters.
            let phase = f32::from((tick + i * 40) % 80) * 0.25;
            walk_to(
                &mut app,
                *target,
                Vec3::new(phase - 8.0, 0.0, f32::from(i) * -1.5 - 3.0),
            );
        }
        step(&mut app, 1);
        for agent in agents {
            let perceived = app.world().get::<Perceived>(agent).expect("perceived");
            for (index, target) in (0u32..).zip(&targets) {
                if let Some(seen) = perceived.get(*target, Sense::Sight) {
                    fold(index + 1);
                    fold(seen.last_known_position.x.to_bits());
                    fold(seen.last_known_position.z.to_bits());
                }
                if let Some(meter) = perceived.meter.iter().find(|m| m.target == *target) {
                    fold(0x100 + index);
                    fold(meter.evidence.to_bits());
                }
            }
        }
    }
    hash
}

#[test]
fn a_run_through_grass_repeats_bit_for_bit() {
    let first = run_digest(4.0);
    assert_eq!(first, run_digest(4.0), "two runs agree");
    assert_ne!(first, run_digest(0.0), "the digest sees the cover");
}
