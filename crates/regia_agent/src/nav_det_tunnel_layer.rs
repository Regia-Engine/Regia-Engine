// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for building and querying a deterministic floor-triangle tunnel layer:
//! `nav.det_tunnel_layer` (ADR-16508).
//!
//! Builds a deterministic grid (at most 64 by 64 cells, optional heightfield in centimeters),
//! constructs [`regia_nav::det::layer::TunnelLayer`] via [`TunnelLayer::build_from_triangles`],
//! closes the returned open-cut mask on the grid, and optionally plans a layered route through
//! [`regia_nav::det::search::plan_layered`]. See `book/agents/det-grid.md`.

use std::sync::Arc;

use regia_app::prelude::*;
use regia_nav::det::grid::{GridSettings, HeightCells, NavGrid, NavStatic, Profile};
use regia_nav::det::layer::{
    FloorTriCm, TUNNEL_COST_PCT, TriangleLayerConfig, TriangleLayerError, TunnelLayer,
};
use regia_nav::det::search::{self, PlanKind, Scratch};
use serde_json::{Map, Value, json};

use crate::params::{check_known_and_types, opt_array, opt_f64, opt_i64, opt_object, opt_u64};
use crate::protocol::{INVALID_PARAMS, RpcError};

const METHOD: &str = "nav.det_tunnel_layer";
const HINT: &str = "see book/agents/det-grid.md";
const MAX_AXIS: i64 = 64;
const MAX_TRIANGLES: usize = 4096;

fn fail(reason: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, reason, message, HINT)
}

fn bad_size(message: impl Into<String>) -> RpcError {
    fail("det_tunnel_bad_size", message)
}

fn bad_triangle(message: impl Into<String>) -> RpcError {
    fail("det_tunnel_bad_triangle", message)
}

fn bad_config(message: impl Into<String>) -> RpcError {
    fail("det_tunnel_bad_config", message)
}

fn bad_query(message: impl Into<String>) -> RpcError {
    fail("det_tunnel_bad_query", message)
}

/// `nav.det_tunnel_layer`: build a deterministic tunnel layer from floor triangles in centimeters
/// and optionally plan a cross-layer route on the resulting grid.
pub fn det_tunnel_layer(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types(METHOD, params, &[])?;
    let width = axis(params, "width")?;
    let height = axis(params, "height")?;
    let cell_m = cell_size(params)?;
    let heights = heights_cm(params, width, height)?;
    let triangles = parse_triangles(params)?;
    let config = parse_config(params)?;
    let closed_nodes = parse_closed_nodes(params)?;
    let route = parse_route_query(params)?;

    let stat = build_static(width, height, cell_m, heights.as_deref())?;
    let (layer, cut) =
        TunnelLayer::build_from_triangles(&triangles, &stat, &config).map_err(map_layer_error)?;
    for &node in &closed_nodes {
        if (node as usize) >= layer.len() {
            return Err(bad_query(format!(
                "closed node {node} is out of range ({} nodes)",
                layer.len()
            )));
        }
    }
    if !closed_nodes.is_empty() {
        layer.set_closed(closed_nodes);
    }

    let cut_cells: Vec<u32> = cut
        .iter()
        .enumerate()
        .filter_map(|(i, &b)| (b != 0).then_some(i as u32))
        .collect();
    let edge_count: usize = layer.adj.iter().map(Vec::len).sum::<usize>() / 2;
    let portals: Vec<[u32; 2]> = layer.portals.iter().map(|&(n, c)| [n, c]).collect();
    let bits_hash = format!("{:016x}", layer.bits_hash());

    let plan_value = if let Some(q) = route {
        let grid = NavGrid::with_closed_cells(stat, cut).map_err(|e| bad_size(e.to_string()))?;
        let mut scratch = Scratch::default();
        match search::plan_layered(
            &grid,
            Some(&layer),
            &mut scratch,
            q.profile,
            q.from,
            q.from_tunnel,
            q.goal,
            q.goal_tunnel,
            q.tunnel_pct,
        ) {
            Some(plan) => {
                let kind = match plan.kind {
                    PlanKind::Full => "full",
                    PlanKind::Partial => "partial",
                    PlanKind::Coarse => "coarse",
                };
                let underground = plan.layers.iter().any(|&u| u);
                json!({
                    "kind": kind,
                    "snapped": plan.snapped,
                    "cells": plan.cells,
                    "waypoints": plan.waypoints,
                    "layers": plan.layers,
                    "underground": underground,
                    "work": plan.work,
                })
            }
            None => Value::Null,
        }
    } else {
        Value::Null
    };

    Ok(json!({
        "nodes": layer.len(),
        "edges": edge_count,
        "portals": portals,
        "junctions": layer.junctions,
        "cut_cells": cut_cells,
        "bits_hash": bits_hash,
        "plan": plan_value,
    }))
}

fn map_layer_error(err: TriangleLayerError) -> RpcError {
    match err {
        TriangleLayerError::NegativeParam(_) => bad_config(err.to_string()),
        TriangleLayerError::TooManyTriangles(_) => bad_triangle(err.to_string()),
        TriangleLayerError::BadCellSize => bad_size(err.to_string()),
    }
}

fn axis(params: &Value, key: &str) -> Result<usize, RpcError> {
    match opt_i64(params, key)? {
        None => Err(bad_size(format!("`{key}` is required"))),
        Some(n) if (2..=MAX_AXIS).contains(&n) => Ok(n as usize),
        Some(_) => Err(bad_size(format!(
            "`{key}` must be an integer from 2 to {MAX_AXIS}"
        ))),
    }
}

fn cell_size(params: &Value) -> Result<f32, RpcError> {
    match opt_f64(params, "cell_m")? {
        None => Ok(5.0),
        Some(v) if v.is_finite() && (0.05..=100.0).contains(&v) => Ok(v as f32),
        Some(_) => Err(bad_size("`cell_m` must be a finite number in 0.05..=100.0")),
    }
}

fn heights_cm(params: &Value, width: usize, height: usize) -> Result<Option<Vec<f32>>, RpcError> {
    let Some(list) = opt_array(params, "heights_cm")? else {
        return Ok(None);
    };
    let expected = width.saturating_mul(height);
    if list.len() != expected {
        return Err(bad_size(format!(
            "`heights_cm` has {} entries, expected {expected}",
            list.len()
        )));
    }
    let mut out = Vec::with_capacity(expected);
    for entry in list {
        let Some(v) = entry.as_i64() else {
            return Err(bad_size("`heights_cm` entries must be integers"));
        };
        let Ok(v) = i32::try_from(v) else {
            return Err(bad_size("`heights_cm` entry out of i32 range"));
        };
        out.push(v as f32 / 100.0);
    }
    Ok(Some(out))
}

fn build_static(
    width: usize,
    height: usize,
    cell_m: f32,
    heights: Option<&[f32]>,
) -> Result<Arc<NavStatic>, RpcError> {
    let mut settings = GridSettings::three_class();
    settings.canvas_cells = [width, height];
    settings.cell_m = cell_m;
    let settings = Arc::new(settings);
    let stat = if let Some(h) = heights {
        let ground = HeightCells::centered(width, height, cell_m, h.to_vec());
        NavStatic::build(Some(&ground), settings)
    } else {
        NavStatic::build(None, settings)
    }
    .map_err(|e| bad_size(e.to_string()))?;
    Ok(Arc::new(stat))
}

fn parse_triangles(params: &Value) -> Result<Vec<FloorTriCm>, RpcError> {
    let Some(list) = opt_array(params, "triangles")? else {
        return Err(bad_triangle("`triangles` is required"));
    };
    if list.len() > MAX_TRIANGLES {
        return Err(bad_triangle(format!(
            "`triangles` has {} entries (at most {MAX_TRIANGLES})",
            list.len()
        )));
    }
    let mut out = Vec::with_capacity(list.len());
    for (idx, item) in list.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(bad_triangle(format!(
                "triangles[{idx}] must be an object {{ verts, passage?, level? }}"
            )));
        };
        for key in obj.keys() {
            if !matches!(key.as_str(), "verts" | "passage" | "level") {
                return Err(bad_triangle(format!(
                    "triangles[{idx}] has unknown field `{key}`"
                )));
            }
        }
        let Some(verts_arr) = opt_array(obj, "verts")? else {
            return Err(bad_triangle(format!("triangles[{idx}].verts is required")));
        };
        if verts_arr.len() != 3 {
            return Err(bad_triangle(format!(
                "triangles[{idx}].verts must have 3 vertices"
            )));
        }
        let mut verts = [[0i32; 3]; 3];
        for (vi, v_val) in verts_arr.iter().enumerate() {
            let Some(coords) = v_val.as_array() else {
                return Err(bad_triangle(format!(
                    "triangles[{idx}].verts[{vi}] must be [x_cm, y_cm, z_cm]"
                )));
            };
            if coords.len() != 3 {
                return Err(bad_triangle(format!(
                    "triangles[{idx}].verts[{vi}] must be [x_cm, y_cm, z_cm]"
                )));
            }
            for (ci, c_val) in coords.iter().enumerate() {
                let Some(n) = c_val.as_i64() else {
                    return Err(bad_triangle(format!(
                        "triangles[{idx}].verts[{vi}][{ci}] must be an integer centimeter"
                    )));
                };
                let Ok(n) = i32::try_from(n) else {
                    return Err(bad_triangle(format!(
                        "triangles[{idx}].verts[{vi}][{ci}] out of i32 range"
                    )));
                };
                verts[vi][ci] = n;
            }
        }
        let passage = match opt_u64(obj, "passage")? {
            None => 0u16,
            Some(p) if p <= u64::from(u16::MAX) => p as u16,
            Some(_) => {
                return Err(bad_triangle(format!(
                    "triangles[{idx}].passage must be 0..=65535"
                )));
            }
        };
        let level = match opt_i64(obj, "level")? {
            None => -1i8,
            Some(l) => i8::try_from(l)
                .map_err(|_| bad_triangle(format!("triangles[{idx}].level must be -128..=127")))?,
        };
        out.push(FloorTriCm::new(verts, passage, level));
    }
    Ok(out)
}

fn parse_config(params: &Value) -> Result<TriangleLayerConfig, RpcError> {
    let mut cfg = TriangleLayerConfig::default();
    let Some(obj) = opt_object(params, "config")? else {
        return Ok(cfg);
    };
    for key in obj.keys() {
        if !matches!(
            key.as_str(),
            "vertex_weld_cm"
                | "portal_max_y_gap_cm"
                | "open_cut_depth_cm"
                | "cut_margin_cm"
                | "ramp_min_dy_cm"
                | "junction_snap_xz_cm"
                | "junction_max_dy_cm"
        ) {
            return Err(bad_config(format!("config has unknown field `{key}`")));
        }
    }
    cfg.vertex_weld_cm = cfg_i32(obj, "vertex_weld_cm", cfg.vertex_weld_cm)?;
    cfg.portal_max_y_gap_cm = cfg_i32(obj, "portal_max_y_gap_cm", cfg.portal_max_y_gap_cm)?;
    cfg.open_cut_depth_cm = cfg_i32(obj, "open_cut_depth_cm", cfg.open_cut_depth_cm)?;
    cfg.cut_margin_cm = cfg_i32(obj, "cut_margin_cm", cfg.cut_margin_cm)?;
    cfg.ramp_min_dy_cm = cfg_i32(obj, "ramp_min_dy_cm", cfg.ramp_min_dy_cm)?;
    cfg.junction_snap_xz_cm = cfg_i32(obj, "junction_snap_xz_cm", cfg.junction_snap_xz_cm)?;
    cfg.junction_max_dy_cm = cfg_i32(obj, "junction_max_dy_cm", cfg.junction_max_dy_cm)?;
    cfg.validate().map_err(map_layer_error)?;
    Ok(cfg)
}

fn cfg_i32(obj: &Map<String, Value>, key: &str, default: i32) -> Result<i32, RpcError> {
    match opt_i64(obj, key)? {
        None => Ok(default),
        Some(n) if (0..=i64::from(i32::MAX)).contains(&n) => Ok(n as i32),
        Some(_) => Err(bad_config(format!(
            "`config.{key}` must be an integer from 0 to {}",
            i32::MAX
        ))),
    }
}

fn parse_closed_nodes(params: &Value) -> Result<Vec<u32>, RpcError> {
    let Some(list) = opt_array(params, "closed_nodes")? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::with_capacity(list.len());
    for entry in list {
        let Some(n) = entry.as_u64() else {
            return Err(bad_query("`closed_nodes` entries must be non-negative integers"));
        };
        if n > u64::from(u32::MAX) {
            return Err(bad_query("`closed_nodes` entry out of u32 range"));
        }
        out.push(n as u32);
    }
    Ok(out)
}

struct RouteQuery {
    from: [f32; 2],
    goal: [f32; 2],
    from_tunnel: Option<u32>,
    goal_tunnel: Option<u32>,
    profile: Profile,
    tunnel_pct: u32,
}

fn parse_route_query(params: &Value) -> Result<Option<RouteQuery>, RpcError> {
    let from = opt_xz(params, "from")?;
    let goal = opt_xz(params, "goal")?;
    let from_tunnel = opt_u32(params, "from_tunnel")?;
    let goal_tunnel = opt_u32(params, "goal_tunnel")?;
    let profile = match opt_u64(params, "profile")? {
        None => Profile(0),
        Some(n) if n <= u64::from(u8::MAX) => Profile(n as u8),
        Some(_) => return Err(bad_query("`profile` must be an index from 0 to 255")),
    };
    let tunnel_pct = match opt_u64(params, "tunnel_pct")? {
        None => TUNNEL_COST_PCT,
        Some(n) if (10..=100).contains(&n) => n as u32,
        Some(_) => return Err(bad_query("`tunnel_pct` must be an integer from 10 to 100")),
    };
    match (from, goal) {
        (None, None) => {
            if from_tunnel.is_some() || goal_tunnel.is_some() {
                return Err(bad_query("`from` and `goal` are required when planning a route"));
            }
            Ok(None)
        }
        (Some(from), Some(goal)) => Ok(Some(RouteQuery {
            from,
            goal,
            from_tunnel,
            goal_tunnel,
            profile,
            tunnel_pct,
        })),
        _ => Err(bad_query("`from` and `goal` must both be provided together")),
    }
}

fn opt_xz(params: &Value, key: &str) -> Result<Option<[f32; 2]>, RpcError> {
    let Some(arr) = opt_array(params, key)? else {
        return Ok(None);
    };
    if arr.len() != 2 {
        return Err(bad_query(format!("`{key}` must be [x, z] in meters")));
    }
    let x = arr[0]
        .as_f64()
        .filter(|v| v.is_finite())
        .ok_or_else(|| bad_query(format!("`{key}[0]` must be a finite number")))?;
    let z = arr[1]
        .as_f64()
        .filter(|v| v.is_finite())
        .ok_or_else(|| bad_query(format!("`{key}[1]` must be a finite number")))?;
    Ok(Some([x as f32, z as f32]))
}

fn opt_u32(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match opt_u64(params, key)? {
        None => Ok(None),
        Some(n) if n <= u64::from(u32::MAX) => Ok(Some(n as u32)),
        Some(_) => Err(bad_query(format!("`{key}` out of u32 range"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(error: &RpcError) -> Option<&str> {
        error.data.as_ref()?.get("code")?.as_str()
    }

    fn call(params: Value) -> Result<Value, RpcError> {
        let mut world = World::new();
        crate::dispatch::call_in_process(&mut world, METHOD, params).expect("method registered")
    }

    fn sample_triangles() -> Value {
        json!([
            { "verts": [[-1500, 0, -500], [-1500, 0, 500], [-500, -400, -500]], "passage": 1 },
            { "verts": [[-1500, 0, 500], [-500, -400, 500], [-500, -400, -500]], "passage": 1 },
            { "verts": [[-500, -400, -500], [-500, -400, 500], [500, 0, -500]], "passage": 2 },
            { "verts": [[-500, -400, 500], [500, 0, 500], [500, 0, -500]], "passage": 2 }
        ])
    }

    #[test]
    fn empty_params_refuses_bad_size() {
        let err = call(json!({})).expect_err("width required");
        assert_eq!(code(&err), Some("det_tunnel_bad_size"));
    }

    #[test]
    fn negative_config_param_refuses_bad_config() {
        let err = call(json!({
            "width": 12,
            "height": 8,
            "triangles": sample_triangles(),
            "config": { "vertex_weld_cm": -1 }
        }))
        .expect_err("negative weld");
        assert_eq!(code(&err), Some("det_tunnel_bad_config"));
    }

    #[test]
    fn half_route_query_refuses_bad_query() {
        let err = call(json!({
            "width": 12,
            "height": 8,
            "triangles": sample_triangles(),
            "from": [-20.0, 0.0]
        }))
        .expect_err("goal missing");
        assert_eq!(code(&err), Some("det_tunnel_bad_query"));
    }

    #[test]
    fn builds_tunnel_layer_and_plans_route_deterministically() {
        // 12 x 8 grid (5 m cells, x in [-30, +25] m) with a 60 m cliff wall along columns 5..=6
        // so the only crossing from x = -25 m to x = +20 m goes underground through the tunnel.
        let mut heights = vec![0i32; 12 * 8];
        for z in 0..8 {
            heights[z * 12 + 5] = 6000;
            heights[z * 12 + 6] = 6000;
        }
        let req = json!({
            "width": 12,
            "height": 8,
            "heights_cm": heights,
            "triangles": [
                { "verts": [[-2000, 0, -500], [-2000, 0, 500], [-1000, -400, -500]], "passage": 1 },
                { "verts": [[-2000, 0, 500], [-1000, -400, 500], [-1000, -400, -500]], "passage": 1 },
                { "verts": [[-1000, -400, -500], [-1000, -400, 500], [1000, -400, -500]], "passage": 0 },
                { "verts": [[-1000, -400, 500], [1000, -400, 500], [1000, -400, -500]], "passage": 0 },
                { "verts": [[1000, -400, -500], [1000, -400, 500], [1500, 0, -500]], "passage": 2 },
                { "verts": [[1000, -400, 500], [1500, 0, 500], [1500, 0, -500]], "passage": 2 }
            ],
            "from": [-25.0, 0.0],
            "goal": [20.0, 0.0]
        });
        let a = call(req.clone()).expect("build a");
        let b = call(req).expect("build b");
        assert_eq!(a, b);
        assert_eq!(a["nodes"], 6);
        assert_eq!(a["portals"].as_array().map(Vec::len), Some(2));
        assert!(!a["cut_cells"].as_array().expect("cut_cells").is_empty());
        assert_eq!(a["plan"]["kind"], "full");
        assert_eq!(a["plan"]["underground"], true);
    }
}
