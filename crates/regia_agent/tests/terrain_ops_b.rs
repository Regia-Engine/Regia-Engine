// SPDX-License-Identifier: MPL-2.0
//! Row C-19 through the public agent dispatcher (ADR-8515): the extended `gen.heightfield` ops,
//! `gen.visual_clamp`, the carving ops of `terrain.apply_operator` and `terrain.analyze`.

use regia_agent::protocol::RpcError;
use regia_agent::{LocalReply, call_local};
use regia_app::prelude::*;
use serde_json::{Value, json};

fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    match call_local(world, method, params, Some("terrain-ops-b-test")) {
        LocalReply::Done(result) => result,
        LocalReply::Pending(_) => panic!("{method} answers immediately"),
    }
}

fn code(e: &RpcError) -> String {
    e.data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn bare_world() -> World {
    let mut world = World::new();
    world.insert_resource(regia_agent::AgentPermissions::default());
    // Mutating calls stamp their change-log entry with the frame count.
    world.insert_resource(regia_app::Time::default());
    world
}

/// A 129 x 129 terrain, 256 m wide (2 m per sample), flat at 0 m with a 30 m cliff from x = 40 m.
fn world_with_cliff() -> World {
    let n = 129u32;
    let heights: Vec<f32> = (0..n * n)
        .map(|i| {
            if f64::from(i % n) * 2.0 - 128.0 >= 40.0 {
                30.0
            } else {
                0.0
            }
        })
        .collect();
    let map = regia_terrain::TerrainMap::from_heights(n, n, heights, 256.0, 64.0, -8.0).expect("map");
    let terrain = regia_terrain::Terrain::new(
        &map.to_heightfield(),
        256.0,
        64.0,
        -8.0,
        regia_terrain::CdlodConfig::default(),
        4,
        regia_terrain::TerrainLayers::default(),
    )
    .expect("terrain");
    let mut world = bare_world();
    world.spawn(terrain);
    world.insert_resource(regia_terrain::TerrainHeightPatches::default());
    world
}

#[test]
fn gen_heightfield_runs_the_carving_ops() {
    let mut world = bare_world();
    let recipe = json!({ "recipe": {
        "width": 129, "height": 129, "spacing": 2.0,
        "ops": [
            { "grooves": { "spacing_m": 16.0, "depth_m": 0.5, "depth_variation": 0.0 } },
            { "carve_channel": { "polyline": [[-120.0, -30.0], [120.0, -30.0]], "width_m": 10.0, "depth_m": 3.0 } },
            { "carve_fjord": { "polyline": [[-120.0, 50.0], [120.0, 50.0]], "floor_height_m": -9.0, "floor_width_m": 12.0 } },
            { "open_pit": { "outline": [[-50.0, -10.0], [50.0, -10.0], [50.0, 30.0], [-50.0, 30.0]],
                "bench_height_m": 3.0, "bench_width_m": 5.0, "benches": 2, "ramp_width_m": 4.0, "ramps": 1, "seed": 4 } }
        ]
    } });
    let out = call(&mut world, "gen.heightfield", recipe.clone()).expect("heightfield");
    assert!((out["min"].as_f64().unwrap_or(0.0) + 9.0).abs() < 1e-3, "{out}");
    assert!(out["max"].as_f64().unwrap_or(1.0) <= 1e-6, "{out}");
    let again = call(&mut world, "gen.heightfield", recipe).expect("again");
    assert_eq!(out["hash"], again["hash"]);
    let bad = call(
        &mut world,
        "gen.heightfield",
        json!({ "recipe": { "width": 33, "height": 33, "ops": [ { "open_pit": { "outline": [[-100.0, -100.0], [100.0, -100.0], [0.0, 100.0]] } } ] } }),
    )
    .expect_err("outline leaves");
    assert_eq!(code(&bad), "gen_invalid_input");
    let unknown = call(
        &mut world,
        "gen.heightfield",
        json!({ "recipe": { "width": 9, "height": 9, "ops": [ { "open_pit": { "depth": 3 } } ] } }),
    )
    .expect_err("unknown field");
    assert_eq!(code(&unknown), "gen_invalid_recipe");
}

#[test]
fn gen_visual_clamp_keeps_triangles_within_the_limit() {
    let mut world = bare_world();
    let out = call(
        &mut world,
        "gen.visual_clamp",
        json!({
            "visual": { "width": 129, "height": 129, "spacing": 1.25, "ops": [
                { "noise": { "noise": { "kind": "value", "seed": 3, "octaves": 4 }, "amplitude": 3.0, "base": -1.5 } } ] },
            "sim": { "width": 33, "height": 33, "spacing": 5.0 }
        }),
    )
    .expect("clamp");
    let report = &out["report"];
    assert_eq!(report["triangles_over"], json!(0), "{out}");
    assert!(
        report["worst_centroid_m"].as_f64().unwrap_or(1.0) <= 0.235,
        "{out}"
    );
    assert!(
        report["drive_max_before_m"].as_f64().unwrap_or(0.0) > 0.5,
        "{out}"
    );
    let bad = call(
        &mut world,
        "gen.visual_clamp",
        json!({ "visual": { "width": 9, "height": 9 }, "sim": { "width": 9, "height": 9 }, "params": { "limit_m": -1.0 } }),
    )
    .expect_err("limit");
    assert_eq!(code(&bad), "op_bad_param");
}

#[test]
fn apply_operator_carves_a_channel_and_an_open_pit() {
    let mut world = world_with_cliff();
    let dry = call(
        &mut world,
        "terrain.apply_operator",
        json!({ "op": "carve_channel", "params": { "polyline": [[-100.0, 0.0], [20.0, 0.0]], "width_m": 8.0, "depth_m": 2.0 }, "dry_run": true }),
    )
    .expect("channel");
    assert!(dry["changed_samples"].as_u64().is_some_and(|n| n > 100), "{dry}");
    assert!(
        (dry["min_delta_m"].as_f64().unwrap_or(0.0) + 2.0).abs() < 1e-3,
        "{dry}"
    );
    assert_eq!(dry["patches"], json!([]));
    let pit = call(
        &mut world,
        "terrain.apply_operator",
        json!({ "op": "open_pit", "params": {
            "outline": [[-110.0, -60.0], [20.0, -60.0], [20.0, 60.0], [-110.0, 60.0]],
            "bench_height_m": 5.0, "bench_width_m": 8.0, "benches": 2,
            "ramp_width_m": 6.0, "ramp_grade_pct": 10.0, "ramps": 1, "seed": 1 } }),
    )
    .expect("pit");
    assert_eq!(pit["pit"]["benches"], json!(2), "{pit}");
    let ramp = &pit["pit"]["ramps"][0];
    assert!(ramp["max_grade"].as_f64().unwrap_or(1.0) <= 0.1 + 1e-9, "{pit}");
    assert!(pit["patches"].as_array().is_some_and(|p| !p.is_empty()), "{pit}");
    let small = call(
        &mut world,
        "terrain.apply_operator",
        json!({ "op": "open_pit", "params": { "outline": [[0.0, 0.0], [6.0, 0.0], [6.0, 6.0], [0.0, 6.0]] }, "dry_run": true }),
    )
    .expect_err("too small");
    assert_eq!(code(&small), "op_pit_too_small");
    let leaves = call(
        &mut world,
        "terrain.apply_operator",
        json!({ "op": "open_pit", "params": { "outline": [[0.0, 0.0], [600.0, 0.0], [0.0, 600.0]] }, "dry_run": true }),
    )
    .expect_err("leaves");
    assert_eq!(code(&leaves), "op_outline_leaves_grid");
}

#[test]
fn analyze_splits_at_the_cliff_and_finds_paths() {
    let mut world = world_with_cliff();
    let comps = call(
        &mut world,
        "terrain.analyze",
        json!({ "kind": "components", "start": [-60.0, 0.0], "goal": [80.0, 0.0] }),
    )
    .expect("components");
    assert_eq!(comps["count"], json!(2), "{comps}");
    assert_eq!(comps["connected"], json!(false), "{comps}");
    let path = call(
        &mut world,
        "terrain.analyze",
        json!({ "kind": "path", "start": [-100.0, -20.0], "goal": [20.0, 30.0] }),
    )
    .expect("path");
    assert_eq!(path["connected"], json!(true), "{path}");
    let blocked = call(
        &mut world,
        "terrain.analyze",
        json!({ "kind": "path", "start": [-100.0, 0.0], "goal": [100.0, 0.0] }),
    )
    .expect("blocked");
    assert_eq!(blocked["connected"], json!(false), "{blocked}");
    assert!(blocked["length_m"].is_null());
    let slope = call(&mut world, "terrain.analyze", json!({ "kind": "slope" })).expect("slope");
    assert!(slope["samples_over"].as_u64().is_some_and(|n| n > 0), "{slope}");
    let steep = call(&mut world, "terrain.analyze", json!({ "kind": "max_slope" })).expect("max");
    assert!(steep["max_slope_deg"].as_f64().unwrap_or(0.0) > 80.0, "{steep}");
    let curv = call(
        &mut world,
        "terrain.analyze",
        json!({ "kind": "curvature", "rect": [0, 0, 16, 16] }),
    )
    .expect("k");
    assert!(
        curv["curvature_per_m"]["max"]
            .as_f64()
            .is_some_and(|k| k.abs() < 1e-9),
        "{curv}"
    );
    let unknown = call(&mut world, "terrain.analyze", json!({ "kind": "erode" })).expect_err("unknown");
    assert_eq!(code(&unknown), "op_unknown");
    let missing = call(
        &mut world,
        "terrain.analyze",
        json!({ "kind": "path", "start": [0.0, 0.0] }),
    )
    .expect_err("goal");
    assert_eq!(code(&missing), "op_bad_param");
}
