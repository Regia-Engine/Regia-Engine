// SPDX-License-Identifier: MPL-2.0
//! Full-stack ECS integration test for `TerrainDeformation` (ADR-16495):
//! proves every terrain height consumer sees `begin/submit/commit` and `restore`:
//! 1. `Terrain.map` + `Terrain.minmax` (CPU mirror and picking)
//! 2. `RuntimeTerrainColliderPlugin` + `regia_physics` (`phys_v2`, Regia's own physics stack)
//!    including raycasts, falling dynamic sphere, and `flush_terrain_collider_rect`
//! 3. `NavWorldPlugin` (`NavTileCache`) incremental rebuild
//! 4. `ScatterRuntimePlugin` (`RuntimeScatter`) instance re-sitting
//! 5. `WaterPlugin` (`WaterShore` / `ShoreField`) shoreline depth and distance update

#![cfg(feature = "client")]

use std::sync::Arc;
use std::time::Duration;

use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::Vec3;
use regia_framework::nav_world::{NavWorldPlugin, terrain_triangles_in};
use regia_framework::terrain_collider::{
    RuntimeTerrainCollider, RuntimeTerrainColliderPlugin, TerrainColliderConfig, flush_terrain_collider_rect,
};
use regia_nav::{NavAgentParams, NavMeshBuildParams, NavTileCache, NavTileCacheParams};
use regia_physics::{
    Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, QueryFilter, RigidBody, WorldQueries,
};
use regia_scene::Transform;
use regia_terrain::water_body::WaterPlugin;
use regia_terrain::water_body::plugin::{TerrainWater, flush_terrain_shore};
use regia_terrain::water_body::shore::WaterShore;
use regia_terrain::{
    CdlodConfig, DeformOp, DeformRegion, FalloffProfile, LayerDesc, MinMaxPyramid, RockStyle, RuntimeScatter,
    ScatterClass, ScatterField, ScatterLibrary, ScatterMeshRef, ScatterRuntimePlugin, ScatterSet,
    ScatterSource, Terrain, TerrainDeformation, TerrainLayers, TerrainMap, TerrainPlugin, WaterPlane,
    commit_terrain_deformation, procedural_rock, restore_terrain_deformation,
};

const N: u32 = 129;
const WORLD_M: f32 = 128.0;

fn base_map() -> TerrainMap {
    TerrainMap::from_heights(N, N, vec![2.0; (N * N) as usize], WORLD_M, 100.0, -50.0).expect("map")
}

fn build_scatter(map: Arc<TerrainMap>) -> ScatterField {
    let set = ScatterSet {
        classes: vec![ScatterClass {
            name: "pebbles".into(),
            meshes: vec![ScatterMeshRef {
                mesh: "pebble".into(),
                weight: 1.0,
                min_scale: 1.0,
                max_scale: 1.0,
                scale_bias: 1.0,
            }],
            cell_size: 4.0,
            density: 1.0,
            align_to_normal: 0.0,
            fade_start: 100.0,
            fade_end: 120.0,
            ..ScatterClass::default()
        }],
        ..ScatterSet::default()
    };
    let mut library = ScatterLibrary::new();
    library.insert(
        "pebble".into(),
        procedural_rock(19, RockStyle::angular([0.4, 0.4, 0.4])),
    );
    let mut field = ScatterField::new(&set, ScatterSource::new(map), &library, 1).expect("scatter");
    field.set_background_streaming(false);
    field.set_resit_budget(usize::MAX);
    field.update([0.0, 10.0, 0.0]);
    field
}

fn build_nav_cache(map: &TerrainMap) -> NavTileCache {
    let mut tris = Vec::new();
    terrain_triangles_in(
        map,
        None,
        Vec3::new(-48.0, -20.0, -48.0),
        Vec3::new(48.0, 20.0, 48.0),
        &mut tris,
    );
    let params = NavTileCacheParams {
        build: NavMeshBuildParams {
            cell_size: 0.5,
            cell_height: 0.25,
            agent: NavAgentParams {
                max_slope: 55.0_f32.to_radians(),
                ..Default::default()
            },
            ..Default::default()
        },
        tile_size: 32,
    };
    NavTileCache::build(params, &tris).expect("initial nav tile cache")
}

fn ray_y(app: &App, x: f32, z: f32) -> Option<f32> {
    let queries = WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: None,
    };
    queries
        .raycast(Vec3::new(x, 60.0, z), Vec3::NEG_Y, 120.0, QueryFilter::new())
        .map(|h| h.point.y)
}

#[test]
fn terrain_deformation_updates_physics_nav_scatter_water_and_restores_cleanly() {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed).add_plugins((
        PhysicsPlugin,
        TerrainPlugin,
        RuntimeTerrainColliderPlugin,
        NavWorldPlugin,
        ScatterRuntimePlugin,
        WaterPlugin,
    ));
    app.insert_resource(TerrainColliderConfig {
        chunk_cells: 32,
        max_chunks_per_frame: 16,
        enabled: true,
    });

    // Confirm Regia's own physics stack (`phys_v2`) is active by default.
    let backend = app.world().resource::<PhysicsWorld>().backend_info();
    assert_eq!(
        backend.name, "phys_v2",
        "expected Regia phys_v2 backend, got {backend:?}"
    );

    let map = base_map();
    let mut terrain = Terrain::new(
        &map.to_heightfield(),
        WORLD_M,
        100.0,
        -50.0,
        CdlodConfig::default(),
        3,
        TerrainLayers {
            layers: vec![LayerDesc::ground()],
            ..Default::default()
        },
    )
    .expect("terrain");
    terrain.map = map.clone();
    terrain.minmax = MinMaxPyramid::build(&terrain.map, 3).expect("minmax");
    terrain.water = Some(WaterPlane {
        level: 0.0,
        ..WaterPlane::default()
    });
    app.world_mut().spawn(terrain);
    app.insert_resource(RuntimeScatter::new(build_scatter(Arc::new(map.clone()))));
    app.insert_resource(build_nav_cache(&map));

    for _ in 0..8 {
        app.update();
    }
    assert!(app.world().resource::<RuntimeTerrainCollider>().is_synced());

    assert!((ray_y(&app, 0.0, 0.0).expect("hit") - 2.0).abs() < 0.05);
    assert!((ray_y(&app, 20.0, 0.0).expect("hit") - 2.0).abs() < 0.05);
    let pre_nav_rev = app.world().resource::<NavTileCache>().revision();

    // Transaction: dig a 5 m deep pit at (0, 0) (drops from +2 m to -3 m, below water level 0 m)
    // and pile a 4 m sand mound at (20, 0) (rises from +2 m to +6 m).
    let tx = app
        .world_mut()
        .resource_mut::<TerrainDeformation>()
        .begin(DeformRegion::Full)
        .expect("begin");
    app.world_mut()
        .resource_mut::<TerrainDeformation>()
        .submit(
            tx,
            DeformOp::Dig {
                center: [0.0, 0.0],
                radius_m: 8.0,
                depth_m: 5.0,
                falloff: FalloffProfile::Quadratic,
            },
        )
        .expect("dig");
    app.world_mut()
        .resource_mut::<TerrainDeformation>()
        .submit(
            tx,
            DeformOp::Add {
                center: [20.0, 0.0],
                radius_m: 6.0,
                height_m: 4.0,
                falloff: FalloffProfile::Smoothstep,
            },
        )
        .expect("add");
    let commit = commit_terrain_deformation(app.world_mut(), tx).expect("commit");
    assert!(commit.volume.removed_m3 > 50.0);
    assert!(commit.volume.added_m3 > 30.0);

    let rebuilt = flush_terrain_collider_rect(app.world_mut(), &commit.dirty_rect);
    assert!(
        rebuilt > 0 && rebuilt < 16,
        "only touched chunks should rebuild, got {rebuilt}"
    );
    {
        let mut q = app.world_mut().query::<&Terrain>();
        let t = q.single(app.world()).expect("terrain");
        let rect = commit.dirty_rect;
        let heights_mm = app
            .world()
            .resource::<TerrainDeformation>()
            .heights_mm_rect(&t.map, &rect);
        let expected_len =
            (rect.col_end - rect.col_start) as usize * (rect.row_end - rect.row_start) as usize;
        assert_eq!(heights_mm.len(), expected_len);
    }

    flush_terrain_shore(app.world_mut());
    app.update();

    // 1. Physics raycast matches carved pit (-3 m) and piled mound (+6 m) before spawning dynamic ball.
    let pit_hit = ray_y(&app, 0.0, 0.0).expect("pit hit");
    let mound_hit = ray_y(&app, 20.0, 0.0).expect("mound hit");
    let far_hit = ray_y(&app, -40.0, -40.0).expect("far hit");
    assert!((pit_hit + 3.0).abs() < 0.05, "physics pit hit {pit_hit}");
    assert!((mound_hit - 6.0).abs() < 0.05, "physics mound hit {mound_hit}");
    assert!((far_hit - 2.0).abs() < 0.05, "physics far hit {far_hit}");

    // 2. Spawn a dynamic sphere over the pit; it falls below pre-dig y = 2.0 m and settles inside (~ -2.6 m).
    let ball = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(1.5, 3.5, 0.0)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.4 },
                ..Collider::default()
            },
        ))
        .id();

    for _ in 0..90 {
        app.update();
    }

    let ball_y = app.world().get::<Transform>(ball).expect("ball").translation.y;
    assert!(
        ball_y < -1.5 && ball_y > -3.2,
        "dynamic ball should rest inside carved pit (~ -2.6 m), got y = {ball_y}"
    );
    app.world_mut().despawn(ball);

    // 3. Navigation mesh rebuilt and dropped into the carved pit.
    let post_nav_rev = app.world().resource::<NavTileCache>().revision();
    assert!(post_nav_rev > pre_nav_rev, "nav cache revision must advance");
    let nav_query = app.world().resource::<NavTileCache>().query();
    let (_, nav_pit) = nav_query
        .find_nearest(Vec3::new(0.0, -2.5, 0.0), Vec3::new(3.0, 6.0, 3.0))
        .expect("nav point in pit");
    assert!(nav_pit.y < 0.0, "nav mesh did not drop into dug pit: {nav_pit:?}");

    // 4. WaterShore updated: pit below water level is wet (depth > 2.5 m, distance > 0).
    let shore_pit = {
        let mut q = app
            .world_mut()
            .query_filtered::<&WaterShore, regia_app::prelude::With<TerrainWater>>();
        q.single(app.world())
            .expect("shore")
            .field
            .sample(0.0, 0.0)
            .expect("shore pit sample")
    };
    assert!(
        shore_pit.depth > 2.5 && shore_pit.distance > 0.0,
        "pit below water should be wet in ShoreField: {shore_pit:?}"
    );

    // 5. Scatter instances inside the pit re-sat below 0 m.
    let min_scatter_y = app
        .world_mut()
        .resource_mut::<RuntimeScatter>()
        .field_mut()
        .instance_models()
        .into_iter()
        .filter(|m| m[3][0].hypot(m[3][2]) < 5.0)
        .map(|m| m[3][1])
        .fold(f32::INFINITY, f32::min);
    assert!(
        min_scatter_y < 0.0,
        "scatter did not re-sit into pit: {min_scatter_y}"
    );

    // Restore back to journal point 0 and verify EVERY consumer reverts cleanly!
    let restore = restore_terrain_deformation(app.world_mut(), 0).expect("restore 0");
    flush_terrain_collider_rect(app.world_mut(), &restore.dirty_rect);
    flush_terrain_shore(app.world_mut());
    for _ in 0..16 {
        app.update();
    }
    assert!((ray_y(&app, 0.0, 0.0).expect("restored hit") - 2.0).abs() < 0.05);
    assert!((ray_y(&app, 20.0, 0.0).expect("restored hit") - 2.0).abs() < 0.05);
    let restored_shore = {
        let mut q = app
            .world_mut()
            .query_filtered::<&WaterShore, regia_app::prelude::With<TerrainWater>>();
        q.single(app.world())
            .expect("shore")
            .field
            .sample(0.0, 0.0)
            .expect("restored shore sample")
    };
    assert!(
        restored_shore.depth < -1.5,
        "restored shore should be dry: {restored_shore:?}"
    );
}
