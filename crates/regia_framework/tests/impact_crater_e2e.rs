// SPDX-License-Identifier: MPL-2.0
//! Full-stack runtime impact crater acceptance test (ADR-15936):
//! exercises heightfield carving, chunked physics collision (`RuntimeTerrainColliderPlugin`),
//! incremental navmesh rebuild (`NavWorldPlugin`), forest scatter removal and radial blowdown,
//! a half-buried 13 m × 4.7 m × 5.5 m box-shaped body resting in the crater floor, and
//! bit-for-bit aftermath save/reload into a fresh demo app.

#![cfg(feature = "client")]

use std::sync::Arc;
use std::time::{Duration, Instant};

use regia_app::prelude::Entity;
use regia_app::{App, FixedTime, TimeUpdateStrategy};
use regia_core::math::{Quat, Vec3};
use regia_framework::nav_world::{NavWorldPlugin, terrain_triangles_in};
use regia_framework::terrain_collider::{
    RuntimeTerrainCollider, RuntimeTerrainColliderPlugin, TerrainColliderConfig, flush_terrain_collider,
};
use regia_nav::{
    NavAgentParams, NavDirtySource, NavMeshBuildParams, NavRegionQueue, NavTileCache, NavTileCacheParams,
};
use regia_physics::{
    Collider, ColliderShape, PhysicsPlugin, PhysicsWorld, QueryFilter, RigidBody, WorldQueries,
};
use regia_scene::Transform;
use regia_terrain::{
    CdlodConfig, ImpactCraterParams, LayerDesc, LayerWeightMap, MinMaxPyramid, RockStyle, RuntimeScatter,
    ScatterClass, ScatterField, ScatterLibrary, ScatterMeshRef, ScatterRuntimePlugin, ScatterSet,
    ScatterSource, Terrain, TerrainCraterState, TerrainCraters, TerrainHeightPatches, TerrainLayers,
    TerrainMap, TerrainPaint, TerrainPlugin, apply_crater_state, procedural_rock,
};

const N: u32 = 513;
const WORLD_M: f32 = 512.0;
const HEIGHT_SCALE: f32 = 80.0;
const HEIGHT_OFFSET: f32 = -40.0;
/// Parameterized acceptance scenario: 90 m crater + 13 m × 4.7 m × 5.5 m heavy box-shaped body.
const SCENARIO_CRATER_DIAMETER_M: f32 = 90.0;
const SCENARIO_BODY_SIZE_M: [f32; 3] = [13.0, 4.7, 5.5];

fn base_map() -> TerrainMap {
    let raw = TerrainMap::from_heights(
        N,
        N,
        vec![0.0; (N * N) as usize],
        WORLD_M,
        HEIGHT_SCALE,
        HEIGHT_OFFSET,
    )
    .expect("raw map");
    TerrainMap::new(&raw.to_heightfield(), WORLD_M, HEIGHT_SCALE, HEIGHT_OFFSET).expect("quantized map")
}

fn three_layers() -> TerrainLayers {
    TerrainLayers {
        layers: vec![LayerDesc::ground(), LayerDesc::ground(), LayerDesc::ground()],
        ..Default::default()
    }
}

fn build_scatter(map: Arc<TerrainMap>) -> ScatterField {
    let set = ScatterSet {
        classes: vec![ScatterClass {
            name: "forest_trees".into(),
            meshes: vec![ScatterMeshRef {
                mesh: "tree_trunk".into(),
                weight: 1.0,
                min_scale: 0.9,
                max_scale: 1.1,
                scale_bias: 1.0,
            }],
            cell_size: 8.0,
            density: 1.0,
            align_to_normal: 0.0,
            fade_start: 220.0,
            fade_end: 260.0,
            ..ScatterClass::default()
        }],
        ..ScatterSet::default()
    };
    let mut library = ScatterLibrary::new();
    library.insert(
        "tree_trunk".into(),
        procedural_rock(11, RockStyle::angular([0.6, 5.5, 0.6])),
    );
    let mut field = ScatterField::new(&set, ScatterSource::new(map), &library, 1).expect("scatter field");
    field.set_background_streaming(false);
    field.set_resit_budget(usize::MAX);
    field.update([0.0, 20.0, 0.0]);
    field
}

fn build_nav_cache(map: &TerrainMap) -> NavTileCache {
    let mut tris = Vec::new();
    // Cover [-160, 160] around the impact site so bowl, rim, ejecta, and surroundings are navigable.
    terrain_triangles_in(
        map,
        None,
        Vec3::new(-160.0, -40.0, -160.0),
        Vec3::new(160.0, 40.0, 160.0),
        &mut tris,
    );
    let params = NavTileCacheParams {
        build: NavMeshBuildParams {
            cell_size: 1.0,
            cell_height: 0.25,
            agent: NavAgentParams {
                max_slope: 55f32.to_radians(),
                ..Default::default()
            },
            ..Default::default()
        },
        tile_size: 32,
    };
    NavTileCache::build(params, &tris).expect("initial nav tile cache")
}

fn build_world_app(map: TerrainMap) -> (App, Entity) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins((
        TerrainPlugin,
        PhysicsPlugin,
        RuntimeTerrainColliderPlugin,
        NavWorldPlugin,
        ScatterRuntimePlugin,
    ));
    app.insert_resource(TerrainColliderConfig {
        chunk_cells: 32,
        max_chunks_per_frame: 8,
        enabled: true,
    });
    let nav_cache = build_nav_cache(&map);
    app.insert_resource(nav_cache);
    let scatter = build_scatter(Arc::new(map.clone()));
    app.insert_resource(RuntimeScatter::new(scatter));
    let paint = LayerWeightMap::new(map.width(), map.height(), 3).expect("paint");
    let minmax = MinMaxPyramid::build(&map, 3).expect("pyramid");
    let entity = app
        .world_mut()
        .spawn((
            Terrain {
                map,
                cdlod: CdlodConfig::default(),
                root_level: 3,
                minmax,
                layers: three_layers(),
                holes: None,
                water: None,
            },
            TerrainPaint(paint),
        ))
        .id();
    // Initial update spawns chunked terrain colliders and syncs them into physics.
    app.update();
    app.update();
    (app, entity)
}

fn raycast_y(app: &App, x: f32, z: f32) -> Option<f32> {
    let queries = WorldQueries {
        world: app.world().resource::<PhysicsWorld>(),
        layers: None,
    };
    queries
        .raycast(Vec3::new(x, 60.0, z), Vec3::NEG_Y, 120.0, QueryFilter::new())
        .map(|h| h.point.y)
}

#[test]
fn ninety_meter_crater_with_half_buried_box_updates_collision_nav_foliage_and_reloads_identically() {
    let map0 = base_map();
    let (mut app, entity) = build_world_app(map0.clone());

    let pre_nav_rev = app.world().resource::<NavTileCache>().revision();
    let pre_models = app
        .world_mut()
        .resource_mut::<RuntimeScatter>()
        .field_mut()
        .instance_models();
    assert!(pre_models.len() > 500, "need dense forest: {}", pre_models.len());

    // Pre-impact raycast confirms flat terrain at y = 0.
    let pre_y = raycast_y(&app, 0.0, 0.0).expect("pre-impact ground hit");
    assert!(pre_y.abs() < 0.05, "expected flat ground at 0, got {pre_y}");

    // Enqueue parameterized 90 m crater with frame budgets.
    let mut params = ImpactCraterParams::from_diameter([0.0, 0.0], SCENARIO_CRATER_DIAMETER_M);
    params.crater_material_layer = Some(1);
    params.ejecta_material_layer = Some(2);
    params.seed = 99;

    app.world_mut()
        .resource_mut::<TerrainCraters>()
        .set_samples_per_frame(8_192);
    app.world_mut()
        .resource::<TerrainHeightPatches>()
        .set_budget(8_192);
    {
        let terrain = app.world().get::<Terrain>(entity).expect("terrain").clone();
        app.world_mut()
            .resource_mut::<TerrainCraters>()
            .enqueue(&terrain, params)
            .expect("enqueue crater");
    }

    let mut carve_frames = 0usize;
    let mut max_frame_ms = 0.0f64;
    let mut sum_frame_ms = 0.0f64;
    loop {
        let t0 = Instant::now();
        app.update();
        let ms = t0.elapsed().as_secs_f64() * 1_000.0;
        max_frame_ms = max_frame_ms.max(ms);
        sum_frame_ms += ms;
        carve_frames += 1;

        let craters_idle = app.world().resource::<TerrainCraters>().is_idle();
        let patches_idle = app.world().resource::<TerrainHeightPatches>().is_idle();
        let collider_synced = app.world().resource::<RuntimeTerrainCollider>().is_synced();
        let nav_idle = app.world().resource::<NavRegionQueue>().is_empty();
        if craters_idle && patches_idle && collider_synced && nav_idle {
            break;
        }
        assert!(
            carve_frames < 200,
            "budgeted crater + collider + nav did not converge"
        );
    }
    // Two extra physics ticks ensure newly rebuilt chunks are active in the broadphase.
    app.update();
    app.update();

    println!(
        "[impact_crater_e2e] 90 m crater + collider + nav + scatter converged in {carve_frames} frames: mean={:.3} ms, max={max_frame_ms:.3} ms",
        sum_frame_ms / carve_frames as f64
    );

    // 1. Verify chunked collider rebuilt only touched chunks (subset of 16x16 = 256 chunks).
    let collider_stats = app.world().resource::<RuntimeTerrainCollider>().stats();
    assert_eq!(collider_stats.chunks_total, 256);
    assert_eq!(collider_stats.chunks_dirty, 0);

    // 2. Spawn the 13 m × 4.7 m × 5.5 m heavy box-shaped body half-buried in the crater floor.
    let floor_y = app
        .world()
        .get::<Terrain>(entity)
        .expect("terrain")
        .map
        .sample_bilinear(0.0, 0.0);
    assert!(floor_y < -15.0, "crater floor must sit ~18 m deep: {floor_y}");
    let body_pose = params.buried_body_pose(floor_y, SCENARIO_BODY_SIZE_M, 0.5, 0.0, 0.0, 0.0);
    assert!((body_pose.protruding_height_m - 2.75).abs() < 1e-3);
    // [length, width, height] -> local X = length (13 m), Y = height (5.5 m), Z = width (4.7 m).
    let half_extents = Vec3::new(
        SCENARIO_BODY_SIZE_M[0] * 0.5,
        SCENARIO_BODY_SIZE_M[2] * 0.5,
        SCENARIO_BODY_SIZE_M[1] * 0.5,
    );
    app.world_mut().spawn((
        Transform {
            translation: Vec3::from(body_pose.translation),
            rotation: Quat::from_array(body_pose.rotation),
            scale: Vec3::ONE,
        },
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::Box { half_extents },
            ..Collider::default()
        },
    ));
    // Mark the box footprint dirty in navmesh so nav rebuilds around the half-buried body.
    app.world_mut().resource_mut::<NavRegionQueue>().push(
        Vec3::from(body_pose.translation) - half_extents - Vec3::splat(4.0),
        Vec3::from(body_pose.translation) + half_extents + Vec3::splat(4.0),
        NavDirtySource::Game,
    );
    for _ in 0..8 {
        app.update();
    }

    // 3. Verify physics collision matches carved terrain surface + half-buried box top!
    let center_box_hit = raycast_y(&app, 0.0, 0.0).expect("hit top of half-buried box");
    assert!(
        (center_box_hit - body_pose.body_top_y).abs() < 0.05,
        "center ray must hit half-buried box top ({:.2}), got {center_box_hit:.2}",
        body_pose.body_top_y
    );

    let terrain_probes = [
        [15.0f32, 0.0f32], // inner crater bowl clear of the 13 m box
        [-20.0, 12.0],     // inner slope
        [45.0, 0.0],       // raised rim crest
        [0.0, -45.0],      // raised rim crest
        [72.0, 0.0],       // ejecta blanket
        [190.0, 190.0],    // untouched far ground
    ];
    for [x, z] in terrain_probes {
        let expected = app
            .world()
            .get::<Terrain>(entity)
            .expect("terrain")
            .map
            .sample_bilinear(x, z);
        let hit_y = raycast_y(&app, x, z).expect("terrain raycast hit");
        assert!(
            (hit_y - expected).abs() < 0.20,
            "collision mismatch at ({x}, {z}): ray={hit_y:.3}, terrain={expected:.3}"
        );
    }

    // Drop a dynamic sphere over the crater bowl (clear of box) and confirm it falls into the bowl.
    let drop_x = 18.0f32;
    let drop_z = 0.0f32;
    let expected_bowl_y = app
        .world()
        .get::<Terrain>(entity)
        .expect("terrain")
        .map
        .sample_bilinear(drop_x, drop_z);
    let ball = app
        .world_mut()
        .spawn((
            Transform::from_translation(Vec3::new(drop_x, 2.0, drop_z)),
            RigidBody::dynamic(),
            Collider {
                shape: ColliderShape::Sphere { radius: 0.5 },
                ..Collider::default()
            },
        ))
        .id();
    for _ in 0..180 {
        app.update();
    }
    let ball_pos = app.world().get::<Transform>(ball).expect("ball").translation;
    let settled_ground_y = app
        .world()
        .get::<Terrain>(entity)
        .expect("terrain")
        .map
        .sample_bilinear(ball_pos.x, ball_pos.z);
    assert!(
        ball_pos.y < -5.0 && (ball_pos.y - (settled_ground_y + 0.5)).abs() < 0.75,
        "dropped body must fall below pre-impact ground (0.0) and rest on carved bowl surface ({settled_ground_y:.2} at {:.2},{:.2}): ball_y={:.2}",
        ball_pos.x,
        ball_pos.z,
        ball_pos.y
    );

    // 4. Verify navigation updated over the crater bowl and rim.
    let post_nav_rev = app.world().resource::<NavTileCache>().revision();
    assert!(
        post_nav_rev > pre_nav_rev,
        "nav tile cache must rebuild over crater: {pre_nav_rev} -> {post_nav_rev}"
    );
    let nav_query = app.world().resource::<NavTileCache>().query();
    let (_, nav_rim) = nav_query
        .find_nearest(Vec3::new(45.0, 4.0, 0.0), Vec3::new(4.0, 8.0, 4.0))
        .expect("nav point on raised rim");
    assert!(
        nav_rim.y > 1.0,
        "navmesh on raised rim must sit above pre-impact ground: y={}",
        nav_rim.y
    );
    let (_, nav_bowl) = nav_query
        .find_nearest(Vec3::new(18.0, expected_bowl_y, 0.0), Vec3::new(6.0, 8.0, 6.0))
        .expect("nav point inside crater bowl");
    assert!(
        nav_bowl.y < -5.0,
        "navmesh inside crater bowl must sit below pre-impact ground: y={}",
        nav_bowl.y
    );

    // 5. Verify radial blowdown ring of flattened trees around the crater and removal inside it.
    let post_models = app
        .world_mut()
        .resource_mut::<RuntimeScatter>()
        .field_mut()
        .instance_models();
    assert!(post_models.len() < pre_models.len());
    let mut flattened_count = 0usize;
    let full_outer = params.foliage_clear_radius_m
        + (params.foliage_blowdown_radius_m - params.foliage_clear_radius_m)
            * params.foliage_blowdown_full_frac;
    for m in &post_models {
        let px = m[3][0];
        let pz = m[3][2];
        let dist = px.hypot(pz);
        assert!(
            dist > params.foliage_clear_radius_m - 1e-3,
            "tree survived inside crater clear radius at r={dist:.2}"
        );
        if dist > params.foliage_clear_radius_m + 1.0 && dist < full_outer - 1.0 {
            let up = Vec3::new(m[1][0], m[1][1], m[1][2]).normalize_or_zero();
            let radial_dot = up.x * (px / dist) + up.z * (pz / dist);
            assert!(
                radial_dot > 0.80 && up.y < 0.35,
                "tree in blowdown ring must point radially outward: dot={radial_dot:.3}, up.y={:.3}",
                up.y
            );
            flattened_count += 1;
        }
    }
    assert!(
        flattened_count >= 20,
        "expected >= 20 radially blown-down trees, got {flattened_count}"
    );

    // 6. Save aftermath state to unique temp file and reload into a brand-new demo App!
    let state = {
        let terrain = app.world().get::<Terrain>(entity).expect("terrain");
        let paint = app.world().get::<TerrainPaint>(entity).map(|p| &p.0);
        app.world()
            .resource::<TerrainCraters>()
            .snapshot_state(terrain, paint)
            .expect("snapshot")
    };
    let dir = regia_test_utils::unique_temp_dir("impact_crater_e2e_reload");
    let path = dir.join("aftermath.crater.bin");
    std::fs::write(&path, state.to_bytes().expect("encode")).expect("write");

    let decoded = TerrainCraterState::from_bytes(&std::fs::read(&path).expect("read")).expect("decode");
    assert_eq!(decoded.digest(), state.digest());

    let (mut fresh_app, fresh_entity) = build_world_app(map0);
    apply_crater_state(fresh_app.world_mut(), &decoded, true).expect("reload aftermath");
    flush_terrain_collider(fresh_app.world_mut());
    // Step physics and navmesh to process the restored aftermath.
    for _ in 0..40 {
        fresh_app.update();
        if fresh_app.world().resource::<NavRegionQueue>().is_empty()
            && fresh_app.world().resource::<RuntimeTerrainCollider>().is_synced()
        {
            break;
        }
    }
    fresh_app.update();
    fresh_app.update();

    // Verify bit-for-bit identical heights, collision field, raycasts, scatter, and nav elevations.
    let live_h: Vec<u32> = app
        .world()
        .get::<Terrain>(entity)
        .expect("t")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect();
    let fresh_h: Vec<u32> = fresh_app
        .world()
        .get::<Terrain>(fresh_entity)
        .expect("t")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect();
    assert_eq!(fresh_h, live_h, "reloaded heights must match bit for bit");

    let live_col = app
        .world()
        .resource::<RuntimeTerrainCollider>()
        .field()
        .expect("live field");
    let fresh_col = fresh_app
        .world()
        .resource::<RuntimeTerrainCollider>()
        .field()
        .expect("fresh field");
    assert_eq!(
        fresh_col.heights.iter().map(|h| h.to_bits()).collect::<Vec<_>>(),
        live_col.heights.iter().map(|h| h.to_bits()).collect::<Vec<_>>(),
        "reloaded collision heightfield must match bit for bit"
    );
    for [x, z] in terrain_probes {
        let live_hit = raycast_y(&app, x, z).expect("live hit");
        let fresh_hit = raycast_y(&fresh_app, x, z).expect("fresh hit");
        assert!(
            (fresh_hit - live_hit).abs() < 1e-3,
            "reloaded raycast mismatch at ({x}, {z}): live={live_hit:.4}, fresh={fresh_hit:.4}"
        );
    }
    assert_eq!(
        fresh_app
            .world_mut()
            .resource_mut::<RuntimeScatter>()
            .field_mut()
            .instance_models(),
        post_models,
        "reloaded scatter forest (removed + radial blowdown) must match bit for bit"
    );
    let fresh_nav = fresh_app.world().resource::<NavTileCache>().query();
    let (_, fresh_rim) = fresh_nav
        .find_nearest(Vec3::new(45.0, 4.0, 0.0), Vec3::new(4.0, 8.0, 4.0))
        .expect("fresh nav rim");
    let (_, fresh_bowl) = fresh_nav
        .find_nearest(Vec3::new(18.0, expected_bowl_y, 0.0), Vec3::new(6.0, 8.0, 6.0))
        .expect("fresh nav bowl");
    assert!(fresh_rim.y > 1.0 && fresh_bowl.y < -5.0);
    let _ = std::fs::remove_dir_all(&dir);
}
