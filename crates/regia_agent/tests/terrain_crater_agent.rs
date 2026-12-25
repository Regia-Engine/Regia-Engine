// SPDX-License-Identifier: MPL-2.0
//! End-to-end agent protocol integration tests for `terrain.carve_crater`, `terrain.crater_state`,
//! `terrain.save_crater_state`, and `terrain.load_crater_state` (ADR-15936,
//! `book/agents/terrain-crater.md`).

use std::path::Path;
use std::time::Duration;

use regia_agent::{AgentSettings, LocalReply, call_local, protocol::RpcError};
use regia_app::{App, FixedTime, Time, TimeUpdateStrategy};
use regia_framework::terrain_collider::{RuntimeTerrainCollider, RuntimeTerrainColliderPlugin};
use regia_physics::PhysicsPlugin;
use regia_terrain::{
    CdlodConfig, LayerDesc, LayerWeightMap, MinMaxPyramid, Terrain, TerrainLayers, TerrainMap, TerrainPaint,
    TerrainPlugin,
};
use serde_json::{Value, json};

fn call(world: &mut regia_app::prelude::World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(res) => res,
        LocalReply::Pending(_) => panic!("{method} unexpectedly deferred"),
    }
}

fn app_with_terrain(project_root: &Path) -> (App, regia_app::prelude::Entity) {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.insert_resource(Time::default());
    app.insert_resource(AgentSettings {
        project_dir: Some(project_root.to_path_buf()),
    });
    app.add_plugins((TerrainPlugin, PhysicsPlugin, RuntimeTerrainColliderPlugin));

    let n = 257u32;
    let raw = TerrainMap::from_heights(n, n, vec![0.0; (n * n) as usize], 256.0, 80.0, -40.0).expect("map");
    let map = TerrainMap::new(&raw.to_heightfield(), 256.0, 80.0, -40.0).expect("quantized");
    let minmax = MinMaxPyramid::build(&map, 2).expect("pyramid");
    let layers = TerrainLayers {
        layers: vec![LayerDesc::ground(), LayerDesc::ground(), LayerDesc::ground()],
        ..Default::default()
    };
    let paint = LayerWeightMap::new(n, n, 3).expect("paint");
    let entity = app
        .world_mut()
        .spawn((
            Terrain {
                map,
                cdlod: CdlodConfig::default(),
                root_level: 2,
                minmax,
                layers,
                holes: None,
                water: None,
            },
            TerrainPaint(paint),
        ))
        .id();
    app.update();
    (app, entity)
}

#[test]
fn agent_budgeted_carve_buried_body_save_and_fresh_app_reload() {
    let root = regia_test_utils::unique_temp_dir("agent_terrain_crater_e2e");
    let (mut app, entity) = app_with_terrain(&root);

    // 1. Inspect empty state.
    let initial = call(app.world_mut(), "terrain.crater_state", json!({})).expect("initial state");
    assert_eq!(initial["has_terrain"], true);
    assert_eq!(initial["idle"], true);
    assert_eq!(initial["craters"].as_array().expect("arr").len(), 0);
    assert!(initial["collider"]["synced"].as_bool().unwrap_or(false));

    // 2. Budgeted 90 m crater carve + 13 x 4.7 x 5.5 m half-buried box pose preview.
    let queued = call(
        app.world_mut(),
        "terrain.carve_crater",
        json!({
            "center": [0.0, 0.0],
            "diameter_m": 90.0,
            "crater_material_layer": 1,
            "ejecta_material_layer": 2,
            "samples_per_frame": 8192,
            "immediate": false,
            "buried_body": { "size_m": [13.0, 4.7, 5.5], "burial_fraction": 0.5 }
        }),
    )
    .expect("queue crater");
    assert_eq!(queued["applied"], true);
    assert_eq!(queued["immediate"], false);
    assert_eq!(queued["pending_craters"], 1);
    assert!(
        queued["buried_body_pose"]["protruding_height_m"]
            .as_f64()
            .expect("protruding")
            > 2.7
    );

    // 3. Trying to save mid-carve must fail with crater_carve_in_progress.
    let busy = call(
        app.world_mut(),
        "terrain.save_crater_state",
        json!({ "path": "aftermath/mid.crater.bin" }),
    )
    .expect_err("cannot save mid-carve");
    assert_eq!(
        busy.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("crater_carve_in_progress")
    );

    // 4. Step frames until crater, height patches, and chunked collider all finish.
    let mut frames = 0usize;
    loop {
        app.update();
        frames += 1;
        let st = call(app.world_mut(), "terrain.crater_state", json!({})).expect("poll state");
        let idle = st["idle"].as_bool().unwrap_or(false);
        let collider_synced = st["collider"]["synced"].as_bool().unwrap_or(false);
        if idle && collider_synced {
            break;
        }
        assert!(frames < 128, "budgeted carve did not finish");
    }
    assert!(frames >= 2, "budgeted carve must span multiple frames: {frames}");

    let done = call(app.world_mut(), "terrain.crater_state", json!({})).expect("done state");
    let digest = done["digest"].as_str().expect("digest").to_owned();
    assert_eq!(done["scorch_count"], 1);
    assert_eq!(done["foliage_zone_count"], 1);
    assert_eq!(done["grass_clear_count"], 1);

    // 5. Save aftermath atomically under project_dir.
    let saved = call(
        app.world_mut(),
        "terrain.save_crater_state",
        json!({ "path": "aftermath/impact.crater.bin" }),
    )
    .expect("save state");
    assert_eq!(saved["digest"], digest);
    assert!(root.join("aftermath/impact.crater.bin").is_file());

    // 6. Reload into a brand-new demo app and verify bit-for-bit parity across heights and collider.
    let (mut fresh, fe) = app_with_terrain(&root);
    let loaded = call(
        fresh.world_mut(),
        "terrain.load_crater_state",
        json!({ "path": "aftermath/impact.crater.bin", "immediate": true }),
    )
    .expect("load state");
    assert_eq!(loaded["digest"], digest);
    assert_eq!(loaded["craters"], 1);
    assert!(fresh.world().resource::<RuntimeTerrainCollider>().is_synced());

    let live_h: Vec<u32> = app
        .world()
        .get::<Terrain>(entity)
        .expect("t")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect();
    let fresh_h: Vec<u32> = fresh
        .world()
        .get::<Terrain>(fe)
        .expect("t")
        .map
        .heights()
        .iter()
        .map(|h| h.to_bits())
        .collect();
    assert_eq!(fresh_h, live_h, "reloaded heights must match bit for bit");
    assert_eq!(
        fresh
            .world()
            .resource::<RuntimeTerrainCollider>()
            .field()
            .expect("fresh col")
            .heights
            .iter()
            .map(|h| h.to_bits())
            .collect::<Vec<_>>(),
        app.world()
            .resource::<RuntimeTerrainCollider>()
            .field()
            .expect("live col")
            .heights
            .iter()
            .map(|h| h.to_bits())
            .collect::<Vec<_>>(),
        "reloaded collider heightfield must match bit for bit"
    );

    let _ = std::fs::remove_dir_all(&root);
}
