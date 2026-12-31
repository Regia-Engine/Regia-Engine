// SPDX-License-Identifier: MPL-2.0
//! The carving and analysis half of the terrain operators (partner absorb row C-19, ADR-8515,
//! `book/agents/terrain-ops.md`):
//!
//! * `terrain.apply_operator` ops `carve_channel`, `carve_fjord`, `grooves` and `open_pit`
//!   (dispatched from [`crate::terrain_ops`]);
//! * `terrain.analyze {kind, rect?, …}`: slope, curvature, steepest step, passable components or a
//!   shortest passable path over the first terrain, read-only;
//! * `gen.visual_clamp {visual, sim, params?}`: builds two `gen.heightfield` recipes and clamps the
//!   visual one to the simulation one, reporting the deviations and a hash.

use regia_app::prelude::*;
use regia_gen::terrain_ops::{
    ChannelParams, FjordParams, GrooveParams, OpGrid, PathParams, PitParams, TerrainOpError,
    VisualClampParams, carve_channel, carve_fjord, carve_open_pit, clamp_visual_to_sim, curvature_map,
    find_path, groove_field, max_slope_degrees, passable_components, slope_map,
};
use regia_gen::{HeightfieldLimits, HeightfieldRecipe, build_heightfield};
use regia_terrain::Terrain;
use regia_terrain::ops::GridFrame;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};
use crate::terrain_runtime::{first_terrain, no_terrain};

/// The `terrain.analyze` kinds.
#[doc(hidden)]
pub const KINDS: &[&str] = &["components", "curvature", "max_slope", "path", "slope", "pads"];

/// The most path points `terrain.analyze` returns.
const MAX_PATH_POINTS: usize = 4096;

const HINT: &str = "see book/agents/terrain-ops.md";

pub(crate) fn op_error(e: &TerrainOpError) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, e.code(), e.to_string(), HINT)
}

fn bad_param(message: impl Into<String>) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, "op_bad_param", message, HINT)
}

fn settings<T: DeserializeOwned>(params: &Value) -> Result<T, RpcError> {
    serde_json::from_value(params.clone()).map_err(|e| bad_param(format!("`params`: {e}")))
}

/// C-18's frame as `regia_gen`'s (the same fields).
pub(crate) fn op_grid(f: &GridFrame) -> OpGrid {
    OpGrid {
        cols: f.cols,
        rows: f.rows,
        cell_m: f.cell_m,
        origin: f.origin,
        first: f.first,
    }
}

/// Runs `carve_channel`, `carve_fjord`, `grooves` or `open_pit`: the new heights and, for `open_pit`, a summary of what it built.
pub(crate) fn run_operator(
    op: &str,
    frame: &GridFrame,
    before: &[f32],
    params: &Value,
) -> Result<(Vec<f32>, Option<Value>), RpcError> {
    let grid = op_grid(frame);
    let _span = tracing::info_span!(target: "regia_agent", "terrain.apply_operator.c19", op).entered();
    let out = match op {
        "carve_channel" => carve_channel(&grid, before, &settings::<ChannelParams>(params)?),
        "carve_fjord" => carve_fjord(&grid, before, &settings::<FjordParams>(params)?),
        "grooves" => groove_field(&grid, before, &settings::<GrooveParams>(params)?),
        _ => {
            let res =
                carve_open_pit(&grid, before, &settings::<PitParams>(params)?).map_err(|e| op_error(&e))?;
            let summary = json!({
                "rim_level_m": res.rim_level_m,
                "floor_level_m": res.floor_level_m,
                "benches": res.benches.len(),
                "ramps": res.ramps.iter().map(|r| json!({
                    "index": r.index,
                    "length_m": r.length_m,
                    "max_grade": r.max_grade,
                    "grade_limit": r.grade_limit,
                    "start": [r.centerline[0][0], r.centerline[0][1], r.centerline[0][2]],
                })).collect::<Vec<_>>(),
                "portals": res.portals.iter().map(|q| json!({
                    "bench_index": q.bench_index,
                    "position": q.position,
                    "elevation_m": q.elevation_m,
                    "tunnel_direction": q.tunnel_direction,
                })).collect::<Vec<_>>(),
                "slumps": res.slumps.len(),
                "warnings": res.warnings,
            });
            return Ok((res.heights, Some(summary)));
        }
    }
    .map_err(|e| op_error(&e))?;
    Ok((out, None))
}

fn stats(v: &[f32]) -> Value {
    let (mut lo, mut hi, mut sum) = (f64::INFINITY, f64::NEG_INFINITY, 0.0);
    for x in v {
        let x = f64::from(*x);
        lo = lo.min(x);
        hi = hi.max(x);
        sum += x;
    }
    json!({ "min": lo, "max": hi, "mean": sum / v.len().max(1) as f64 })
}

fn f64_param(params: &Value, name: &str, default: f64) -> Result<f64, RpcError> {
    match params.get(name) {
        None => Ok(default),
        Some(v) => v
            .as_f64()
            .filter(|x| x.is_finite())
            .ok_or_else(|| bad_param(format!("`{name}` must be a finite number"))),
    }
}

fn point_param(params: &Value, name: &str) -> Result<[f64; 2], RpcError> {
    let v = params
        .get(name)
        .ok_or_else(|| bad_param(format!("`{name}` [x, z] is required for kind path")))?;
    serde_json::from_value::<[f64; 2]>(v.clone())
        .map_err(|_| bad_param(format!("`{name}` must be [x, z] in meters")))
}

/// `terrain.analyze {kind, rect?, max_slope_deg?, max_slope?, start?, goal?}`.
pub fn analyze(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let kind = params.get("kind").and_then(Value::as_str).ok_or_else(|| {
        RpcError::invalid_params(format!("`kind` is required: one of {}", KINDS.join(", ")))
    })?;
    if !KINDS.contains(&kind) {
        return Err(RpcError::new(
            protocol::INVALID_PARAMS,
            "op_unknown",
            format!("unknown analysis `{kind}`"),
            format!("`kind` is one of {}", KINDS.join(", ")),
        ));
    }
    let entity = first_terrain(world).ok_or_else(no_terrain)?;
    let Some(terrain) = world.get::<Terrain>(entity) else {
        return Err(no_terrain());
    };
    let map = &terrain.map;
    let rect = crate::terrain_ops::window(params, map.width(), map.height())?;
    let full = GridFrame::of_map(map);
    let frame = GridFrame::new(rect[2] - rect[0], rect[3] - rect[1], full.cell_m, full.origin)
        .and_then(|f| f.with_first([rect[0], rect[1]]))
        .map_err(|e| crate::terrain_ops::op_error(&e))?;
    let w = map.width() as usize;
    let heights: Vec<f32> = (rect[1] as usize..rect[3] as usize)
        .flat_map(|r| {
            map.heights()[r * w + rect[0] as usize..r * w + rect[2] as usize]
                .iter()
                .copied()
        })
        .collect();
    let grid = op_grid(&frame);
    let _span = tracing::info_span!(target: "regia_agent", "terrain.analyze", kind).entered();
    let mut out = json!({ "kind": kind, "rect": rect });
    match kind {
        "pads" => {
            let req: crate::terrain_offline::PadSearchRequest =
                settings(params.get("params").unwrap_or(&Value::Null))?;
            let (search, safety) = req.into_parts();
            out["pads"] = json!(
                regia_terrain::ops::tools::rank_pads_safe(&frame, &heights, &search, &safety)
                    .map_err(|e| crate::terrain_ops::op_error(&e))?
            );
        }
        "slope" => {
            let limit = f64_param(params, "max_slope_deg", 30.0)?;
            let s = slope_map(&grid, &heights, true).map_err(|e| op_error(&e))?;
            let over = s.iter().filter(|d| f64::from(**d) > limit).count();
            out["slope_deg"] = stats(&s);
            out["max_slope_deg"] = json!(limit);
            out["samples_over"] = json!(over);
            out["share_over"] = json!(over as f64 / s.len() as f64);
        }
        "curvature" => {
            let k = curvature_map(&grid, &heights).map_err(|e| op_error(&e))?;
            out["curvature_per_m"] = stats(&k);
        }
        "max_slope" => {
            out["max_slope_deg"] = json!(max_slope_degrees(&grid, &heights).map_err(|e| op_error(&e))?);
        }
        "components" => {
            let limit = f64_param(params, "max_slope", 0.25)?;
            let c = passable_components(&grid, &heights, limit).map_err(|e| op_error(&e))?;
            let mut order: Vec<usize> = (0..c.sizes.len()).collect();
            order.sort_by(|a, b| c.sizes[*b].cmp(&c.sizes[*a]).then(a.cmp(b)));
            out["max_slope"] = json!(limit);
            out["count"] = json!(c.count);
            out["largest"] = json!(
                order
                    .iter()
                    .take(8)
                    .map(|i| json!({ "label": i, "samples": c.sizes[*i] }))
                    .collect::<Vec<_>>()
            );
            if params.get("start").is_some() && params.get("goal").is_some() {
                let idx = |q: [f64; 2]| {
                    let g = grid.grid_of(q[0], q[1]);
                    let (cc, rr) = (g[0].round_ties_even(), g[1].round_ties_even());
                    (cc >= 0.0 && rr >= 0.0 && cc < f64::from(grid.cols) && rr < f64::from(grid.rows))
                        .then(|| rr as usize * grid.cols as usize + cc as usize)
                };
                let (a, b) = (
                    idx(point_param(params, "start")?),
                    idx(point_param(params, "goal")?),
                );
                out["connected"] = json!(matches!((a, b), (Some(a), Some(b)) if c.connected(a, b)));
            }
        }
        _ => {
            let p = PathParams::new(f64_param(params, "max_slope_deg", 30.0)?);
            let r = find_path(
                &grid,
                &heights,
                point_param(params, "start")?,
                point_param(params, "goal")?,
                &p,
            )
            .map_err(|e| op_error(&e))?;
            out["connected"] = json!(r.connected);
            out["length_m"] = if r.connected {
                json!(r.length_m)
            } else {
                Value::Null
            };
            out["reason"] = json!(r.reason);
            out["points"] = json!(r.path.len());
            out["truncated"] = json!(r.path.len() > MAX_PATH_POINTS);
            out["path"] = json!(r.path.iter().take(MAX_PATH_POINTS).collect::<Vec<_>>());
        }
    }
    Ok(out)
}

fn recipe(name: &str, params: &Value) -> Result<HeightfieldRecipe, RpcError> {
    let raw = params.get(name).ok_or_else(|| {
        RpcError::invalid_params(format!("`{name}` (a gen.heightfield recipe) is required"))
    })?;
    if !raw.is_object() {
        return Err(RpcError::wrong_type(name, "an object"));
    }
    serde_json::from_value(raw.clone()).map_err(|e| {
        RpcError::new(
            protocol::INVALID_PARAMS,
            "gen_invalid_recipe",
            format!("gen.visual_clamp: {name}: {e}"),
            "see agents/gen-textures in the book for the recipe shape",
        )
    })
}

/// `gen.visual_clamp {visual, sim, params?}`.
#[doc(hidden)]
pub fn visual_clamp(params: &Value) -> Result<Value, RpcError> {
    let gen_err = |e: regia_gen::GenError| {
        RpcError::new(
            protocol::INVALID_PARAMS,
            e.code(),
            format!("gen.visual_clamp: {e}"),
            "see agents/gen-textures in the book for the recipe shape and limits",
        )
    };
    let limits = HeightfieldLimits::default();
    let vis = build_heightfield(&recipe("visual", params)?, &limits).map_err(gen_err)?;
    let sim = build_heightfield(&recipe("sim", params)?, &limits).map_err(gen_err)?;
    let p: VisualClampParams = match params.get("params") {
        None => VisualClampParams::default(),
        Some(v) => settings(v)?,
    };
    let _span = tracing::info_span!(target: "regia_agent", "gen.visual_clamp").entered();
    let (heights, report) = clamp_visual_to_sim(
        &OpGrid::of_heightfield(&vis),
        &vis.heights,
        &OpGrid::of_heightfield(&sim),
        &sim.heights,
        &p,
    )
    .map_err(|e| op_error(&e))?;
    let out = regia_gen::Heightfield { heights, ..vis };
    Ok(json!({
        "width": out.width,
        "height": out.height,
        "hash": out.hash(),
        "report": report,
        "limit_m": p.limit_m,
    }))
}
