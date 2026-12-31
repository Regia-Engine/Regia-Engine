// SPDX-License-Identifier: MPL-2.0
//! The shallow-water window is a visual tier that follows the camera and runs on the graphics card. A floating
//! body must move the same with it on, off, or missing (spec 148 § 12).

use std::time::Duration;

use regia_app::prelude::*;
use regia_app::{FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_ecs::ecs::system::SystemState;
use regia_framework::buoyancy::BuoyancyPlugin;
use regia_physics::{Collider, ColliderShape, Mass, PhysicsPlugin, PhysicsPose, RigidBody};
use regia_render::RenderDevice;
use regia_scene::Transform;
use regia_terrain::shallow_water::{
    ShallowCoupling, ShallowWaterConfig, ShallowWaterPlugin, ShallowWaterSettings, ShallowWaterState,
};
use regia_terrain::water_body::float::{FRESH_WATER_DENSITY, Floater, sphere_volume};
use regia_terrain::water_body::{WaterBody, WaterLook};
use regia_terrain::{VisualWaterQuery, WaterPlugin};

const LEVEL: f32 = 2.0;
const RADIUS: f32 = 0.5;

/// FNV-1a over the bits of the ball's pose at every step, and whether the visual water stood above the lake.
fn drop_ball(shallow: bool) -> (u64, bool) {
    let (pose, visual, _) = drop_over_bed(shallow, None);
    (pose, visual)
}

/// With a bed, exercise the same terrain and moving disc on both sides of the sediment switch.
fn drop_over_bed(shallow: bool, bed: Option<bool>) -> (u64, bool, u64) {
    use regia_terrain::shallow_water::{SedimentConfig, ShallowDisc, ShallowDiscs};
    use regia_terrain::{MinMaxPyramid, Terrain, TerrainMap};
    let sediment = bed.unwrap_or_default();
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed)
        .add_plugins((PhysicsPlugin, WaterPlugin, BuoyancyPlugin, ShallowWaterPlugin));
    app.insert_resource(RenderDevice::shared_headless().expect("headless GPU device"));
    app.insert_resource(ShallowWaterSettings {
        enabled: shallow,
        config: ShallowWaterConfig {
            size: 32,
            rest_level: Some(LEVEL + 3.0),
            sediment: SedimentConfig {
                enabled: sediment,
                ..Default::default()
            },
            coupling: ShallowCoupling {
                bodies: bed.is_some(),
                query: true,
                wetness: true,
                ..ShallowCoupling::default()
            },
            ..ShallowWaterConfig::default()
        },
    });
    let ground = bed.map(|_| {
        let map = TerrainMap::from_heights(33, 33, vec![0.0; 33 * 33], 16.0, 10.0, -5.0).expect("ground");
        let minmax = MinMaxPyramid::build(&map, 2).expect("pyramid");
        let ground = app
            .world_mut()
            .spawn(Terrain {
                map,
                minmax,
                root_level: 2,
                cdlod: Default::default(),
                layers: Default::default(),
                holes: None,
                water: None,
            })
            .id();
        app.insert_resource(ShallowDiscs(vec![ShallowDisc {
            center: [1.0, -1.0],
            radius: 2.0,
            bottom: 0.0,
            velocity: [1.0, 0.0],
        }]));
        ground
    });
    app.world_mut().spawn(WaterBody::plane(
        [0.0, LEVEL, 0.0],
        [50.0, 50.0],
        WaterLook::lake(),
    ));
    let mass = 0.5 * FRESH_WATER_DENSITY * sphere_volume(RADIUS);
    let ball = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(1.0, LEVEL + 0.5, -1.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: RADIUS },
                ..Collider::default()
            },
            Mass::Explicit {
                mass,
                center_of_mass: Vec3::ZERO,
                principal_inertia: Vec3::splat(0.4 * mass * RADIUS * RADIUS),
            },
            Floater::sphere(RADIUS),
        ))
        .id();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut moved = false;
    for _ in 0..240 {
        app.update();
        app.world_mut().run_schedule(Render);
        if let Some(pose) = app.world().get::<PhysicsPose>(ball) {
            assert!(pose.translation.is_finite());
            moved |= pose.translation.y < LEVEL + RADIUS;
            for value in pose.translation.to_array() {
                hash = (hash ^ u64::from(value.to_bits())).wrapping_mul(0x0100_0000_01b3);
            }
        }
    }
    assert!(moved, "the pose history must include the ball falling");
    let runs = app.world().resource::<ShallowWaterState>().gpu().is_some();
    assert_eq!(runs, shallow);
    if sediment {
        let mut state = app.world_mut().resource_mut::<ShallowWaterState>();
        let layer = state
            .gpu_mut()
            .expect("window")
            .read_sediment()
            .expect("read")
            .expect("layer");
        assert!(layer.budget().suspended > 0.0);
        assert!(layer.cells().iter().any(|cell| cell.offset != 0.0));
    }
    let ground_hash = ground.map_or(0, |ground| {
        let heights = app.world().get::<Terrain>(ground).expect("terrain").map.heights();
        assert!(heights.iter().all(|v| v.to_bits() == 0), "the flat bed changed");
        heights.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, v| {
            (h ^ u64::from(v.to_bits())).wrapping_mul(0x0100_0000_01b3)
        })
    });
    let world = app.world_mut();
    let mut query = SystemState::<VisualWaterQuery>::new(world);
    let query = query.get(world).expect("valid params");
    let visual = query.surface(1.0, -1.0).expect("water").1.height;
    (hash, visual > LEVEL + 1.0, ground_hash)
}

#[test]
fn buoyancy_never_reads_the_shallow_tier() {
    let (off, on) = (drop_ball(false), drop_ball(true));
    assert_eq!((off.1, on.1), (false, true), "the visual query sees the window");
    assert_eq!(off.0, on.0, "the ball moved differently with the window on");
}

#[test]
fn simulation_ground_is_untouched() {
    let (physics, _, ground) = drop_over_bed(true, Some(false));
    let (stirred, _, bed) = drop_over_bed(true, Some(true));
    eprintln!("sediment off/on: poses {physics:016x}/{stirred:016x}, ground {ground:016x}/{bed:016x}");
    assert_eq!(physics, stirred, "pose history");
    assert_eq!(ground, bed, "terrain heights");
}
