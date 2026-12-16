// SPDX-License-Identifier: MPL-2.0
//! The carving and analysis nodes (partner absorb row C-19, ADR-8515): `terrain.carve_channel`,
//! `terrain.carve_fjord`, `terrain.grooves`, `terrain.open_pit` (bake-only terrain edits) and
//! `terrain.slope_mask`. No GPU.

mod common;

use std::sync::Arc;

use common::{box_shape, compile, graph, node};
use regia_core::math::Vec3;
use regia_procgen::data::{GroundData, SplineData};
use regia_procgen::exec::{Frame, SelfInfo, StaticSnapshot, TerrainEditGate, TerrainEditRecord};
use regia_procgen::{Bundle, CancelToken, DataItem, Evaluator, Payload, ProcGraph, RunInputs, RunResult};
use regia_scene::spline::Spline;
use regia_terrain::TerrainMap;

const N: u32 = 257; // 512 m at 2 m per sample
const RECT: &str = "[-200.0, -200.0, 200.0, 200.0]";

/// A map rising 0.1 m per meter toward +X.
fn tilted_map() -> TerrainMap {
    let heights: Vec<f32> = (0..N * N)
        .map(|i| (f64::from(i % N) * 2.0 - 256.0) as f32 * 0.1)
        .collect();
    TerrainMap::from_heights(N, N, heights, 512.0, 1.0, 0.0).expect("map")
}

fn flat_map(h: f32) -> TerrainMap {
    TerrainMap::from_heights(N, N, vec![h; (N * N) as usize], 512.0, 1.0, 0.0).expect("map")
}

fn snapshot_of(map: &TerrainMap) -> StaticSnapshot {
    StaticSnapshot {
        self_info: Some(SelfInfo {
            guid: regia_core::id::Guid(7),
            name: "gen".into(),
            bounds: box_shape([0.0; 3], [300.0; 3], 0.0),
        }),
        ground: Some(Arc::new(GroundData::capture(
            map,
            [-200.0, -200.0, 200.0, 200.0],
            2,
        ))),
        ..StaticSnapshot::default()
    }
}

fn run(
    g: &ProcGraph,
    map: &TerrainMap,
    input: Option<Bundle>,
    gate: TerrainEditGate,
) -> Result<RunResult, regia_procgen::RunError> {
    let frame = Frame {
        graph_inputs: input.map(|b| ("pts".to_string(), b)).into_iter().collect(),
        ..Frame::default()
    };
    let mut ri = RunInputs::new(Arc::new(snapshot_of(map)), 5);
    ri.terrain_edits = gate;
    Evaluator::new().run_frame(&compile(g), &ri, &CancelToken::new(), &frame)
}

fn settings(text: &str) -> Vec<(&str, &str)> {
    text.split(';')
        .filter(|kv| !kv.is_empty())
        .filter_map(|kv| kv.split_once('='))
        .collect()
}

/// `graph.input("pts")` and `in.ground` into a node, its `out` to `graph.output`.
fn input_graph(ty: &str, set: &str) -> ProcGraph {
    graph(
        vec![
            (1, node("graph.input", &[("pin", "\"pts\"")])),
            (2, node("in.ground", &[("rect", RECT)])),
            (3, node(ty, &settings(set))),
            (4, node("graph.output", &[])),
        ],
        &[(1, "out", 3, "in"), (2, "out", 3, "ground"), (3, "out", 4, "in")],
    )
}

fn ground_graph(ty: &str, set: &str) -> ProcGraph {
    graph(
        vec![
            (1, node("in.ground", &[("rect", RECT)])),
            (2, node(ty, &settings(set))),
            (3, node("graph.output", &[])),
        ],
        &[(1, "out", 2, "ground"), (2, "out", 3, "in")],
    )
}

fn spline(points: &[[f32; 3]], closed: bool) -> Bundle {
    let mut s = Spline::through(points.iter().map(|p| Vec3::new(p[0], p[1], p[2])));
    if closed {
        s = s.closed();
    }
    Bundle::one(DataItem::new(Payload::Spline(Arc::new(SplineData::new(s)))))
}

/// The map with `records` written in order.
fn applied(map: &TerrainMap, records: &[TerrainEditRecord]) -> Vec<f32> {
    let w = map.width() as usize;
    let mut h = map.heights().to_vec();
    for rec in records {
        let rw = (rec.rect[2] - rec.rect[0]) as usize;
        for (k, v) in rec.samples.iter().enumerate() {
            let (c, r) = (rec.rect[0] as usize + k % rw, rec.rect[1] as usize + k / rw);
            h[r * w + c] = *v;
        }
    }
    h
}

/// Height of the full-map sample nearest world `(x, z)`.
fn sample(h: &[f32], x: f64, z: f64) -> f32 {
    let (c, r) = (
        ((x + 256.0) / 2.0).round() as usize,
        ((z + 256.0) / 2.0).round() as usize,
    );
    h[r * N as usize + c]
}

#[test]
fn channel_node_floor_never_rises_downstream() {
    let map = tilted_map();
    let line = spline(&[[-150.0, 0.0, 0.0], [0.0, 0.0, 0.0], [150.0, 0.0, 0.0]], false);
    let r = run(
        &input_graph("terrain.carve_channel", "width_m=16.0;depth_m=4.0"),
        &map,
        Some(line),
        TerrainEditGate::Allowed,
    )
    .expect("bake");
    assert_eq!(r.output.terrain_edits.len(), 1);
    let h = applied(&map, &r.output.terrain_edits);
    let floor: Vec<f32> = (-140..=140)
        .step_by(2)
        .map(|x| sample(&h, f64::from(x), 0.0))
        .collect();
    for w in floor.windows(2) {
        assert!(
            w[1] <= w[0] + 1e-4,
            "the floor rises downstream: {} -> {}",
            w[0],
            w[1]
        );
    }
    // The cut is at least the depth at the upstream end and nothing outside the banks moves.
    assert!(sample(&h, -140.0, 0.0) <= sample(map.heights(), -140.0, 0.0) - 4.0 + 1e-3);
    assert_eq!(sample(&h, 0.0, 100.0), sample(map.heights(), 0.0, 100.0));
}

#[test]
fn fjord_node_has_a_flat_floor() {
    let map = flat_map(40.0);
    let line = spline(&[[-150.0, 0.0, -20.0], [150.0, 0.0, -20.0]], false);
    let r = run(
        &input_graph(
            "terrain.carve_fjord",
            "floor_height_m=-5.0;floor_width_m=30.0;wall_slope_deg=60.0",
        ),
        &map,
        Some(line),
        TerrainEditGate::Allowed,
    )
    .expect("bake");
    let h = applied(&map, &r.output.terrain_edits);
    for x in (-120..=120).step_by(10) {
        for dz in [-12, 0, 12] {
            let v = sample(&h, f64::from(x), -20.0 + f64::from(dz));
            assert!((v + 5.0).abs() < 1e-4, "floor at ({x}, {dz}): {v}");
        }
    }
    assert_eq!(sample(&h, 0.0, 150.0), 40.0);
}

#[test]
fn open_pit_node_carves_benches_and_outputs_portals() {
    let map = flat_map(100.0);
    let ring = spline(
        &[
            [-150.0, 0.0, -150.0],
            [150.0, 0.0, -150.0],
            [150.0, 0.0, 150.0],
            [-150.0, 0.0, 150.0],
        ],
        true,
    );
    let set = settings(
        "bench_height_m=8.0;bench_width_m=12.0;benches=3;ramp_width_m=8.0;ramp_grade_pct=10.0;ramps=1;portals_per_bench=2",
    );
    // The portals go to a second graph output.
    let g = graph(
        vec![
            (1, node("graph.input", &[("pin", "\"pts\"")])),
            (2, node("in.ground", &[("rect", RECT)])),
            (3, node("terrain.open_pit", &set)),
            (4, node("graph.output", &[])),
            (5, node("graph.output", &[("pin", "\"portals\"")])),
        ],
        &[
            (1, "out", 3, "in"),
            (2, "out", 3, "ground"),
            (3, "out", 4, "in"),
            (3, "portals", 5, "in"),
        ],
    );
    let r = run(&g, &map, Some(ring), TerrainEditGate::Allowed).expect("bake");
    let h = applied(&map, &r.output.terrain_edits);
    let floor = sample(&h, 0.0, 0.0);
    assert!((floor - 76.0).abs() < 1e-3, "floor {floor} (100 - 3 x 8)");
    // The closed spline passes through the corners and bulges out between them: diagonally past a
    // corner is outside the rim.
    for (x, z) in [(195.0, 195.0), (-195.0, -195.0), (195.0, -195.0), (-195.0, 195.0)] {
        assert_eq!(
            sample(&h, x, z),
            100.0,
            "outside the rim at ({x}, {z}) is untouched"
        );
    }
    let portals = r
        .output
        .graph_outputs
        .get("portals")
        .and_then(|b| b.0.first())
        .and_then(|i| match &i.payload {
            Payload::Points(p) => Some(p.len()),
            _ => None,
        })
        .unwrap_or(0);
    assert!(portals >= 2, "{portals} portals");
}

#[test]
fn grooves_and_slope_mask_nodes() {
    let map = flat_map(10.0);
    let r = run(
        &ground_graph(
            "terrain.grooves",
            "spacing_m=20.0;depth_m=2.0;depth_variation=0.0",
        ),
        &map,
        None,
        TerrainEditGate::Allowed,
    )
    .expect("bake");
    let h = applied(&map, &r.output.terrain_edits);
    let lo = h.iter().copied().fold(f32::INFINITY, f32::min);
    assert!((lo - 8.0).abs() < 0.05, "{lo}");
    // A slope mask of flat ground is 1 everywhere and edits nothing.
    let m = run(
        &ground_graph("terrain.slope_mask", ""),
        &map,
        None,
        TerrainEditGate::NotAllowed,
    )
    .expect("mask");
    assert!(m.output.terrain_edits.is_empty());
    let values = m
        .output
        .graph_outputs
        .get("out")
        .and_then(|b| b.0.first())
        .and_then(|i| match &i.payload {
            Payload::Mask(mask) => Some(mask.values.clone()),
            _ => None,
        })
        .expect("a mask");
    assert!(values.iter().all(|v| *v == 1.0));
    let bad = run(
        &ground_graph("terrain.slope_mask", "min_deg=40.0;max_deg=10.0"),
        &map,
        None,
        TerrainEditGate::Allowed,
    )
    .expect_err("inverted range");
    assert_eq!(bad.code(), "op_bad_param");
}

#[test]
fn every_carving_node_respects_the_edit_gates() {
    let map = flat_map(10.0);
    for (gate, code) in [
        (TerrainEditGate::NotAllowed, "terrain_edits_not_allowed"),
        (TerrainEditGate::NotBaked, "flatten_runtime_forbidden"),
    ] {
        let err = run(&ground_graph("terrain.grooves", ""), &map, None, gate).expect_err("gated");
        assert_eq!(err.code(), code);
        for ty in ["terrain.carve_channel", "terrain.carve_fjord", "terrain.open_pit"] {
            let line = spline(&[[-50.0, 0.0, 0.0], [50.0, 0.0, 0.0]], ty == "terrain.open_pit");
            let err = run(&input_graph(ty, ""), &map, Some(line), gate).expect_err("gated");
            assert_eq!(err.code(), code, "{ty}");
        }
    }
}
