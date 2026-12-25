// SPDX-License-Identifier: MPL-2.0
//! `terrain.erode_grid` and `terrain.erode_thermal_aniso` (ADR-15404): bake-only terrain edits
//! that also output flow, deposit and wear masks. No GPU.

mod common;

use std::sync::Arc;

use common::{box_shape, compile, graph, node};
use regia_procgen::data::GroundData;
use regia_procgen::exec::{Frame, SelfInfo, StaticSnapshot, TerrainEditGate, TerrainEditRecord};
use regia_procgen::{CancelToken, Evaluator, Payload, ProcGraph, RunInputs, RunResult};
use regia_terrain::TerrainMap;

const N: u32 = 257; // 512 m at 2 m per sample
const RECT: &str = "[-200.0, -200.0, 200.0, 200.0]";

/// A V valley along Z (its floor on x = 0, walls rising 0.2 m per meter) that also falls 0.02 m
/// per meter toward +Z.
fn valley_map() -> TerrainMap {
    let heights: Vec<f32> = (0..N * N)
        .map(|i| {
            let x = f64::from(i % N) * 2.0 - 256.0;
            let z = f64::from(i / N) * 2.0 - 256.0;
            (x.abs() * 0.2 - z * 0.02 + 20.0) as f32
        })
        .collect();
    TerrainMap::from_heights(N, N, heights, 512.0, 1.0, 0.0).expect("map")
}

fn run(g: &ProcGraph, map: &TerrainMap, gate: TerrainEditGate) -> Result<RunResult, regia_procgen::RunError> {
    run_with_budget(g, map, gate, regia_procgen::RunLimits::DESKTOP.memory_bytes)
}

fn run_with_budget(
    g: &ProcGraph,
    map: &TerrainMap,
    gate: TerrainEditGate,
    memory_bytes: usize,
) -> Result<RunResult, regia_procgen::RunError> {
    let snapshot = StaticSnapshot {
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
    };
    let mut ri = RunInputs::new(Arc::new(snapshot), 5);
    ri.terrain_edits = gate;
    ri.limits.memory_bytes = memory_bytes;
    Evaluator::new().run_frame(&compile(g), &ri, &CancelToken::new(), &Frame::default())
}

fn settings(text: &str) -> Vec<(&str, &str)> {
    text.split(';')
        .filter(|kv| !kv.is_empty())
        .filter_map(|kv| kv.split_once('='))
        .collect()
}

/// `in.ground` into the node; `out` and the three mask pins each to a graph output of that name.
fn erosion_graph(ty: &str, set: &str) -> ProcGraph {
    graph(
        vec![
            (1, node("in.ground", &[("rect", RECT)])),
            (2, node(ty, &settings(set))),
            (3, node("graph.output", &[])),
            (4, node("graph.output", &[("pin", "\"flow\"")])),
            (5, node("graph.output", &[("pin", "\"deposit\"")])),
            (6, node("graph.output", &[("pin", "\"wear\"")])),
        ],
        &[
            (1, "out", 2, "ground"),
            (2, "out", 3, "in"),
            (2, "flow", 4, "in"),
            (2, "deposit", 5, "in"),
            (2, "wear", 6, "in"),
        ],
    )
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

/// The mask on graph output `pin`: `(cols, rows, values)`.
fn mask(r: &RunResult, pin: &str) -> (u32, u32, Vec<f32>) {
    r.output
        .graph_outputs
        .get(pin)
        .and_then(|b| b.0.first())
        .and_then(|i| match &i.payload {
            Payload::Mask(m) => Some((m.width, m.height, m.values.clone())),
            _ => None,
        })
        .expect("a mask")
}

fn sum(h: &[f32]) -> f64 {
    h.iter().map(|v| f64::from(*v)).sum()
}

#[test]
fn erode_grid_edits_the_ground_and_flow_follows_the_valley() {
    let map = valley_map();
    let g = erosion_graph("terrain.erode_grid", "iterations=40;rain=0.02");
    let r = run(&g, &map, TerrainEditGate::Allowed).expect("bake");
    assert_eq!(r.output.terrain_edits.len(), 1);
    let h = applied(&map, &r.output.terrain_edits);
    // The edited region is closed at its edge, so its volume holds up to rounding.
    let (before, after) = (sum(map.heights()), sum(&h));
    assert!((before - after).abs() < before * 1e-6, "{before} vs {after}");
    let (cols, rows, flow) = mask(&r, "flow");
    assert_eq!(flow.len(), (cols * rows) as usize);
    assert!(flow.iter().all(|v| (0.0..=1.0).contains(v)));
    let (c, w) = ((cols / 2) as usize, cols as usize);
    let (mut axis, mut flank) = (0.0f64, 0.0f64);
    for z in 10..rows as usize - 10 {
        axis += f64::from(flow[z * w + c]);
        flank += f64::from(flow[z * w + 10]) + f64::from(flow[z * w + w - 11]);
    }
    assert!(axis > flank * 2.0, "axis {axis} flank {flank}");
    for pin in ["deposit", "wear"] {
        let (mc, mr, v) = mask(&r, pin);
        assert_eq!((mc, mr), (cols, rows));
        assert!(v.iter().any(|x| *x > 0.0), "{pin} is empty");
    }
    // Same seed and inputs: same edit bytes.
    let again = run(&g, &map, TerrainEditGate::Allowed).expect("bake");
    assert_eq!(
        again.output.terrain_edits[0].samples,
        r.output.terrain_edits[0].samples
    );
}

#[test]
fn erode_thermal_aniso_sheds_toward_the_dip() {
    let map = valley_map();
    let steep = "talus_dip=0.05;talus_scarp=0.6;amount=0.5;iterations=20";
    let r = run(
        &erosion_graph("terrain.erode_thermal_aniso", &format!("{steep};dip_deg=0.0")),
        &map,
        TerrainEditGate::Allowed,
    )
    .expect("bake");
    assert_eq!(r.output.terrain_edits.len(), 1);
    let h = applied(&map, &r.output.terrain_edits);
    let (before, after) = (sum(map.heights()), sum(&h));
    assert!((before - after).abs() < before * 1e-6, "{before} vs {after}");
    // Dip toward +X: the wall facing -X (the valley's west wall drops toward +X) sheds more than
    // the east wall, whose downhill step points against the dip.
    let w = N as usize;
    let (mut west, mut east) = (0.0f64, 0.0f64);
    for z in 40..w - 40 {
        for x in 40..w / 2 - 4 {
            west += f64::from(map.heights()[z * w + x] - h[z * w + x]).abs();
        }
        for x in w / 2 + 4..w - 40 {
            east += f64::from(map.heights()[z * w + x] - h[z * w + x]).abs();
        }
    }
    assert!(west > east, "west {west} east {east}");
    let (cols, rows, flow) = mask(&r, "flow");
    assert_eq!(flow.len(), (cols * rows) as usize);
}

#[test]
fn erosion_nodes_respect_the_edit_gates() {
    let map = valley_map();
    for (gate, code) in [
        (TerrainEditGate::NotAllowed, "terrain_edits_not_allowed"),
        (TerrainEditGate::NotBaked, "flatten_runtime_forbidden"),
    ] {
        for ty in ["terrain.erode_grid", "terrain.erode_thermal_aniso"] {
            let err = run(&erosion_graph(ty, "iterations=2"), &map, gate).expect_err("gated");
            assert_eq!(err.code(), code, "{ty}");
        }
    }
}

#[test]
fn erosion_refuses_working_buffers_above_the_run_budget() {
    let map = valley_map();
    for ty in ["terrain.erode_grid", "terrain.erode_thermal_aniso"] {
        let Err(err) = run_with_budget(
            &erosion_graph(ty, "iterations=2"),
            &map,
            TerrainEditGate::Allowed,
            1_100_000,
        ) else {
            panic!("the input and output fit, but the erosion working set does not");
        };
        assert_eq!(err.code(), "limit_exceeded", "{ty}: {err:?}");
        assert!(format!("{err:?}").contains("estimated peak"), "{err:?}");
    }
}
