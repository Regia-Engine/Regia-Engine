// SPDX-License-Identifier: MPL-2.0
//! End-to-end agent protocol integration test for `terrain.deform_*` (ADR-16495).

use std::path::Path;
use std::time::Duration;

use regia_agent::{AgentSettings, LocalReply, call_local, protocol::RpcError};
use regia_app::{App, FixedTime, Time, TimeUpdateStrategy};
use regia_framework::terrain_collider::{RuntimeTerrainCollider, RuntimeTerrainColliderPlugin};
use regia_physics::PhysicsPlugin;
use regia_terrain::{
    CaveBoundary, CaveEntranceMm, CaveVolumeMm, CdlodConfig, Terrain, TerrainDeformation, TerrainLayers,
    TerrainPlugin,
};
use serde_json::{Value, json};

fn call(world: &mut regia_app::prelude::World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, None) {
        LocalReply::Done(res) => res,
        LocalReply::Pending(_) => panic!("{method} unexpectedly deferred"),
    }
}

fn app_with_terrain(project_root: &Path) -> App {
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
    app.add_plugins((PhysicsPlugin, TerrainPlugin, RuntimeTerrainColliderPlugin));
    let hf = regia_asset::Heightfield {
        width: 65,
        height: 65,
        samples: vec![32768; 65 * 65],
    };
    let terrain = Terrain::new(
        &hf,
        64.0,
        100.0,
        -50.0,
        CdlodConfig::default(),
        3,
        TerrainLayers::default(),
    )
    .expect("terrain");
    app.world_mut().spawn(terrain);
    app.update();
    app
}

#[test]
fn agent_terrain_deform_begin_submit_commit_restore_and_late_join_save_load() {
    let dir = regia_test_utils::unique_temp_dir("terrain_deform_agent");
    let mut app = app_with_terrain(&dir);

    let mut cb = CaveBoundary::new(1_000);
    cb.volumes
        .push(CaveVolumeMm::from_meters([-10.0, -6.0, -4.0], [-2.0, -2.0, 4.0]));
    cb.entrances.push(CaveEntranceMm::from_meters(
        [6.0, 0.0, -3.0],
        [12.0, 2.0, 3.0],
        0.0,
        2.0,
    ));
    app.world_mut()
        .resource_mut::<TerrainDeformation>()
        .set_cave_boundary(Some(cb.clone()));

    // 1. Begin -> Submit -> Commit
    let begin = call(app.world_mut(), "terrain.deform_begin", json!({})).expect("begin");
    let tx_id = begin["tx_id"].as_u64().expect("tx_id");

    // Duplicate begin fails with deform_tx_open.
    let dup =
        call(app.world_mut(), "terrain.deform_begin", json!({})).expect_err("duplicate begin must fail");
    assert_eq!(
        dup.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("deform_tx_open")
    );

    call(
        app.world_mut(),
        "terrain.deform_submit",
        json!({
            "tx_id": tx_id,
            "op": "dig",
            "center": [-6.0, 0.0],
            "radius_m": 4.0,
            "depth_m": 8.0,
            "falloff": "flat"
        }),
    )
    .expect("dig over cave");
    call(
        app.world_mut(),
        "terrain.deform_submit",
        json!({
            "tx_id": tx_id,
            "op": "add",
            "center": [9.0, 0.0],
            "radius_m": 3.0,
            "height_m": 5.0,
            "falloff": "flat"
        }),
    )
    .expect("add at entrance");
    call(
        app.world_mut(),
        "terrain.deform_submit",
        json!({
            "tx_id": tx_id,
            "op": "crater",
            "center": [0.0, 14.0],
            "radius_m": 5.0,
            "depth_m": 2.0,
            "rim_height_m": 0.4,
            "falloff": "quadratic"
        }),
    )
    .expect("crater");

    let commit = call(
        app.world_mut(),
        "terrain.deform_commit",
        json!({ "tx_id": tx_id, "flush_collider": true }),
    )
    .expect("commit");
    assert_eq!(commit["seq"], 1);
    assert_eq!(commit["journal_len"], 1);
    assert!(commit["cave_clamped_samples"].as_u64().unwrap_or(0) > 0);
    assert!(commit["volume"]["removed_m3"].as_f64().unwrap_or(0.0) > 0.0);
    assert!(commit["chunks_rebuilt"].as_u64().unwrap_or(0) > 0);
    let digest_after_1 = commit["digest"].as_str().expect("digest").to_string();

    assert!(app.world().resource::<RuntimeTerrainCollider>().is_synced());

    // 2. State reports journal_len, last_commit_volume, and cave_boundaries.
    let state = call(app.world_mut(), "terrain.deform_state", json!({})).expect("state");
    assert_eq!(state["journal_len"], 1);
    assert_eq!(state["digest"], digest_after_1);
    assert_eq!(state["cave_boundaries"]["volumes"], 1);
    assert_eq!(state["cave_boundaries"]["entrances"], 1);
    assert!(state["last_commit_volume"]["removed_m3"].as_f64().unwrap_or(0.0) > 0.0);

    // 3. Save both journal and compacted snapshot under project root (confinement checked).
    let escaped = call(
        app.world_mut(),
        "terrain.deform_save",
        json!({ "path": "../escape.rgtd" }),
    )
    .expect_err("path outside project must be denied");
    assert_eq!(
        escaped.data.as_ref().and_then(|d| d["code"].as_str()),
        Some("F0002")
    );
    assert_eq!(
        escaped.data.as_ref().and_then(|d| d["reason"].as_str()),
        Some("path_outside_project")
    );

    let saved_j = call(
        app.world_mut(),
        "terrain.deform_save",
        json!({ "path": "deform/session.rgtd", "mode": "journal" }),
    )
    .expect("save journal");
    assert_eq!(saved_j["mode"], "journal");
    assert_eq!(saved_j["digest"], digest_after_1);

    let saved_s = call(
        app.world_mut(),
        "terrain.deform_save",
        json!({ "path": "deform/session.rgts", "mode": "snapshot" }),
    )
    .expect("save snapshot");
    assert_eq!(saved_s["mode"], "snapshot");
    assert_eq!(saved_s["digest"], digest_after_1);

    let server_bits: Vec<u32> = {
        let mut q = app.world_mut().query::<&Terrain>();
        q.single(app.world())
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect()
    };

    // 4. Restore back to journal point 0.
    let restored = call(
        app.world_mut(),
        "terrain.deform_restore",
        json!({ "point": 0, "flush_collider": true }),
    )
    .expect("restore 0");
    assert_eq!(restored["journal_len"], 0);
    assert_eq!(restored["entries_rolled_back"], 1);

    // 5. Late-join client 1 loads journal -> bit-identical heights.
    let mut client1 = app_with_terrain(&dir);
    client1
        .world_mut()
        .resource_mut::<TerrainDeformation>()
        .set_cave_boundary(Some(cb));
    let loaded_j = call(
        client1.world_mut(),
        "terrain.deform_load",
        json!({ "path": "deform/session.rgtd" }),
    )
    .expect("load journal");
    assert_eq!(loaded_j["mode"], "journal");
    assert_eq!(loaded_j["digest"], digest_after_1);
    let client1_bits: Vec<u32> = {
        let mut q = client1.world_mut().query::<&Terrain>();
        q.single(client1.world())
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect()
    };
    assert_eq!(client1_bits, server_bits);

    // 6. Late-join client 2 loads compacted snapshot -> bit-identical heights.
    let mut client2 = app_with_terrain(&dir);
    let loaded_s = call(
        client2.world_mut(),
        "terrain.deform_load",
        json!({ "path": "deform/session.rgts" }),
    )
    .expect("load snapshot");
    assert_eq!(loaded_s["mode"], "snapshot");
    assert_eq!(loaded_s["digest"], digest_after_1);
    let client2_bits: Vec<u32> = {
        let mut q = client2.world_mut().query::<&Terrain>();
        q.single(client2.world())
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect()
    };
    assert_eq!(client2_bits, server_bits);

    let _ = std::fs::remove_dir_all(&dir);
}
