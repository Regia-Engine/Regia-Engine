// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for volumetric sparse-voxel-octree flight navigation (ADR-17305,
//! `book/agents/navigation-flight.md`): `nav.flight_build`, `nav.flight_path`, and
//! `nav.flight_status`.

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_nav::det::flight::{FlightBuildError, FlightJobStatus, FlightQueryError, FlightScratch};
use regia_nav::{
    DetFlightQueryError, DetFlightView, FlightAgentState, FlightCrowd, FlightNavParams, FlightNoFlyVolume,
    FlightQueryConstraints, FlightQueryQueue, FlightRoute, FlightTileCache, vec3_to_mm,
};
use serde_json::{Value, json};

use crate::nav::vec3_param;
use crate::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};

fn flight_error(code: i64, regia_code: &str, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code,
        message: message.into(),
        data: Some(json!({
            "code": regia_code,
            "reason": reason,
            "hint": "see book/agents/navigation-flight.md",
        })),
    }
}

fn build_error(err: &FlightBuildError) -> RpcError {
    flight_error(INVALID_PARAMS, "F0002", err.code(), err.to_string())
}

fn query_error(err: &FlightQueryError) -> RpcError {
    flight_error(INVALID_PARAMS, "F0002", err.code(), err.to_string())
}

fn no_octree() -> RpcError {
    flight_error(
        NOT_FOUND,
        "F0003",
        "nav_flight_no_octree",
        "no FlightTileCache in this app: call nav.flight_build or insert a regia_nav::FlightTileCache",
    )
}

fn no_det_octree() -> RpcError {
    flight_error(
        NOT_FOUND,
        "F0003",
        "nav_flight_no_det_octree",
        "no published FlightOctree in DetFlightView: call nav.flight_build with publish_det=true or publish via DetFlightView::publish",
    )
}

fn v3(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

fn parse_vec3_value(value: &Value, label: &str) -> Result<Vec3, RpcError> {
    let arr = value
        .as_array()
        .filter(|a| a.len() == 3)
        .ok_or_else(|| RpcError::invalid_params(format!("`{label}` must be [x, y, z]")))?;
    let mut c = [0.0f32; 3];
    for (i, item) in arr.iter().enumerate() {
        let n = item
            .as_f64()
            .ok_or_else(|| RpcError::invalid_params(format!("`{label}` must be three numbers")))?;
        c[i] = n as f32;
    }
    let out = Vec3::from_array(c);
    if !out.is_finite() {
        return Err(RpcError::invalid_params(format!(
            "`{label}` must contain finite f32 coordinates"
        )));
    }
    Ok(out)
}

fn push_box_tris(out: &mut Vec<[Vec3; 3]>, lo: Vec3, hi: Vec3) {
    let min = lo.min(hi);
    let max = lo.max(hi);
    let v = [
        Vec3::new(min.x, min.y, min.z),
        Vec3::new(max.x, min.y, min.z),
        Vec3::new(max.x, max.y, min.z),
        Vec3::new(min.x, max.y, min.z),
        Vec3::new(min.x, min.y, max.z),
        Vec3::new(max.x, min.y, max.z),
        Vec3::new(max.x, max.y, max.z),
        Vec3::new(min.x, max.y, max.z),
    ];
    let faces = [
        [0, 1, 2, 3],
        [5, 4, 7, 6],
        [4, 0, 3, 7],
        [1, 5, 6, 2],
        [4, 5, 1, 0],
        [3, 2, 6, 7],
    ];
    for f in faces {
        out.push([v[f[0]], v[f[1]], v[f[2]]]);
        out.push([v[f[0]], v[f[2]], v[f[3]]]);
    }
}

fn parse_triangles(params: &Value) -> Result<Vec<[Vec3; 3]>, RpcError> {
    let mut tris = Vec::new();
    if let Some(arr) = params.get("triangles") {
        let items = arr
            .as_array()
            .ok_or_else(|| RpcError::invalid_params("`triangles` must be an array"))?;
        tris.reserve(items.len());
        for (i, item) in items.iter().enumerate() {
            let verts = item.as_array().filter(|a| a.len() == 3).ok_or_else(|| {
                RpcError::invalid_params(format!("triangles[{i}] must be three [x, y, z] vertices"))
            })?;
            let a = parse_vec3_value(&verts[0], "triangles[i][0]")?;
            let b = parse_vec3_value(&verts[1], "triangles[i][1]")?;
            let c = parse_vec3_value(&verts[2], "triangles[i][2]")?;
            tris.push([a, b, c]);
        }
    }
    if let Some(boxes) = params.get("boxes") {
        let items = boxes
            .as_array()
            .ok_or_else(|| RpcError::invalid_params("`boxes` must be an array"))?;
        tris.reserve(items.len() * 12);
        for (i, item) in items.iter().enumerate() {
            let lo = vec3_param(item, "min")
                .map_err(|_| RpcError::invalid_params(format!("boxes[{i}].min must be [x, y, z]")))?;
            let hi = vec3_param(item, "max")
                .map_err(|_| RpcError::invalid_params(format!("boxes[{i}].max must be [x, y, z]")))?;
            push_box_tris(&mut tris, lo, hi);
        }
    }
    Ok(tris)
}

fn parse_no_fly(params: &Value) -> Result<Vec<FlightNoFlyVolume>, RpcError> {
    let Some(raw) = params.get("no_fly") else {
        return Ok(Vec::new());
    };
    let items = raw
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("`no_fly` must be an array"))?;
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let shape = item.get("shape").and_then(Value::as_str).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "no_fly[{i}].shape must be \"box\", \"cylinder\", or \"sphere\""
            ))
        })?;
        match shape {
            "box" => {
                let min = vec3_param(item, "min")?;
                let max = vec3_param(item, "max")?;
                out.push(FlightNoFlyVolume::Box { min, max });
            }
            "cylinder" => {
                let base = vec3_param(item, "base")?;
                let radius = crate::params::opt_f64(item, "radius")?
                    .ok_or_else(|| RpcError::invalid_params("no_fly cylinder needs `radius`"))?
                    as f32;
                let height = crate::params::opt_f64(item, "height")?
                    .ok_or_else(|| RpcError::invalid_params("no_fly cylinder needs `height`"))?
                    as f32;
                out.push(FlightNoFlyVolume::Cylinder { base, radius, height });
            }
            "sphere" => {
                let center = vec3_param(item, "center")?;
                let radius = crate::params::opt_f64(item, "radius")?
                    .ok_or_else(|| RpcError::invalid_params("no_fly sphere needs `radius`"))?
                    as f32;
                out.push(FlightNoFlyVolume::Sphere { center, radius });
            }
            _ => {
                return Err(RpcError::invalid_params(format!(
                    "no_fly[{i}].shape `{shape}` must be \"box\", \"cylinder\", or \"sphere\""
                )));
            }
        }
    }
    Ok(out)
}

fn bounds_json(bounds: Option<(Vec3, Vec3)>) -> Value {
    match bounds {
        Some((lo, hi)) => json!({ "min": v3(lo), "max": v3(hi) }),
        None => Value::Null,
    }
}

/// `nav.flight_build`: builds a volumetric [`FlightTileCache`] from triangle/box geometry (or
/// incrementally rebuilds one dirty region when `region` is provided).
pub fn flight_build(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let tris = parse_triangles(params)?;
    let publish_det = crate::params::opt_bool(params, "publish_det")?.unwrap_or(false);

    if let Some(region) = params.get("region") {
        let min = vec3_param(region, "min")?;
        let max = vec3_param(region, "max")?;
        let create_missing = crate::params::opt_bool(region, "create_missing")?.unwrap_or(false);
        let Some(mut cache) = world.get_resource_mut::<FlightTileCache>() else {
            return Err(no_octree());
        };
        let rebuilt = cache
            .rebuild_region(min, max, &tris, create_missing)
            .map_err(|e| build_error(&e))?;
        let reply = json!({
            "mode": "region",
            "tiles": cache.tile_count(),
            "rebuilt_tiles": rebuilt.rebuilt.iter().map(|c| [c.x, c.y, c.z]).collect::<Vec<_>>(),
            "nodes": cache.node_count(),
            "leaf_bricks": cache.leaf_brick_count(),
            "occupied_voxels": cache.occupied_voxel_count(),
            "memory_bytes": cache.memory_bytes(),
            "max_memory_bytes": cache.params().max_memory_bytes,
            "revision": cache.revision(),
            "digest": format!("{:016x}", cache.content_digest()),
            "bounds": bounds_json(cache.bounds()),
        });
        if publish_det {
            let octree_clone = cache.octree().clone();
            let mut view = world.get_resource_or_insert_with::<DetFlightView>(Default::default);
            let next_tick = view.tick.saturating_add(1);
            view.publish(next_tick, &octree_clone);
        }
        return Ok(reply);
    }

    let defaults = FlightNavParams::default();
    let voxel_size = crate::params::opt_f64(params, "voxel_size")?.map_or(defaults.voxel_size, |v| v as f32);
    let tile_voxels = crate::params::opt_u64(params, "tile_voxels")?
        .map_or(defaults.tile_voxels, |v| v.min(u64::from(u16::MAX)) as u16);
    let agent_radius =
        crate::params::opt_f64(params, "agent_radius")?.map_or(defaults.agent_radius, |v| v as f32);
    let max_memory_bytes =
        crate::params::opt_u64(params, "max_memory_bytes")?.map_or(defaults.max_memory_bytes, |v| v as usize);
    let sky_padding =
        crate::params::opt_f64(params, "sky_padding")?.map_or(defaults.sky_padding, |v| v as f32);
    let bounds_min = match params.get("bounds_min") {
        Some(v) => Some(parse_vec3_value(v, "bounds_min")?),
        None => None,
    };
    let bounds_max = match params.get("bounds_max") {
        Some(v) => Some(parse_vec3_value(v, "bounds_max")?),
        None => None,
    };
    let threads = crate::params::opt_u64(params, "threads")?.map_or(1usize, |v| v as usize);

    let nav_params = FlightNavParams {
        voxel_size,
        tile_voxels,
        agent_radius,
        max_memory_bytes,
        bounds_min,
        bounds_max,
        sky_padding,
    };

    let cache = FlightTileCache::build_parallel(nav_params, &tris, threads).map_err(|e| build_error(&e))?;
    let reply = json!({
        "mode": "full",
        "tiles": cache.tile_count(),
        "rebuilt_tiles": [],
        "nodes": cache.node_count(),
        "leaf_bricks": cache.leaf_brick_count(),
        "occupied_voxels": cache.occupied_voxel_count(),
        "memory_bytes": cache.memory_bytes(),
        "max_memory_bytes": cache.params().max_memory_bytes,
        "revision": cache.revision(),
        "digest": format!("{:016x}", cache.content_digest()),
        "bounds": bounds_json(cache.bounds()),
    });

    if publish_det {
        let mut view = world.get_resource_or_insert_with::<DetFlightView>(Default::default);
        let next_tick = view.tick.saturating_add(1);
        view.publish(next_tick, cache.octree());
    }
    world.insert_resource(cache);
    Ok(reply)
}

/// `nav.flight_path`: plans an any-angle 3D path over [`FlightTileCache`] (or [`DetFlightView`]
/// when `det: true`), supporting altitude bands, no-fly volumes, and optional time-sliced budgets.
pub fn flight_path(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let from = vec3_param(params, "from")?;
    let to = vec3_param(params, "to")?;
    let defaults = FlightQueryConstraints::default();
    let min_altitude = crate::params::opt_f64(params, "min_altitude")?.map(|v| v as f32);
    let max_altitude = crate::params::opt_f64(params, "max_altitude")?.map(|v| v as f32);
    let snap_radius =
        crate::params::opt_f64(params, "snap_radius")?.map_or(defaults.snap_radius, |v| v as f32);
    let max_expansions = crate::params::opt_u64(params, "max_expansions")?
        .map_or(defaults.max_expansions, |v| v.min(u64::from(u32::MAX)) as u32);
    let smooth = crate::params::opt_bool(params, "smooth")?.unwrap_or(defaults.smooth);
    let smooth_iterations = crate::params::opt_u64(params, "smooth_iterations")?
        .map_or(defaults.smooth_iterations, |v| v.min(u64::from(u8::MAX)) as u8);
    let no_fly = parse_no_fly(params)?;
    let budget_per_step = match crate::params::opt_u64(params, "budget_per_step")? {
        Some(budget @ 1..=100_000) => Some(budget as u32),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`budget_per_step` must be in 1..=100000",
            ));
        }
        None => None,
    };
    let use_det = crate::params::opt_bool(params, "det")?.unwrap_or(false);

    let constraints = FlightQueryConstraints {
        min_altitude,
        max_altitude,
        no_fly,
        snap_radius,
        max_expansions,
        cost: defaults.cost,
        smooth,
        smooth_iterations,
    };
    let det_constraints = constraints.to_det().map_err(|e| query_error(&e))?;

    // Select one snapshot for the entire request. A published view can outlive the live cache.
    let (octree, view) = if use_det {
        let view = world.get_resource::<DetFlightView>().ok_or_else(no_det_octree)?;
        (view.octree.as_deref().ok_or_else(no_det_octree)?, Some(view))
    } else {
        let cache = world.get_resource::<FlightTileCache>().ok_or_else(no_octree)?;
        (cache.octree(), None)
    };
    let start = vec3_to_mm(from);
    let goal = vec3_to_mm(to);
    let (result, slices) = if let Some(budget) = budget_per_step {
        let mut count = 0u32;
        let path = octree
            .start_path_job(start, goal, det_constraints)
            .and_then(|mut job| {
                loop {
                    count += 1;
                    match job.step(octree, budget) {
                        FlightJobStatus::InProgress { .. } => continue,
                        FlightJobStatus::Complete(path) => break Ok(path),
                        FlightJobStatus::Failed(err) => break Err(err),
                    }
                }
            });
        (path, count)
    } else if let Some(view) = view {
        // One-shot queries reuse the published view's search buffers.
        let path = match view.query(start, goal, &det_constraints) {
            Ok(answer) => Ok(answer.path),
            Err(DetFlightQueryError::NoOctree) => return Err(no_det_octree()),
            Err(DetFlightQueryError::Query(err)) => Err(err),
        };
        (path, 1)
    } else {
        (
            octree.find_path(start, goal, &det_constraints, &mut FlightScratch::default()),
            1,
        )
    };

    let rev = octree.revision();
    let octree_digest = format!("{:016x}", octree.content_digest());
    let result = result.map(FlightRoute::from);
    match result {
        Ok(route) => Ok(json!({
            "path": {
                "waypoints": route.waypoints.iter().copied().map(v3).collect::<Vec<_>>(),
                "length": route.length,
                "cost": route.cost,
                "expansions": route.expansions,
                "snapped_start": route.snapped_start,
                "snapped_goal": route.snapped_goal,
                "digest": format!("{:016x}", route.digest),
                "slices": slices,
            },
            "reason": Value::Null,
            "revision": rev,
            "octree_digest": octree_digest,
            "det": use_det,
        })),
        Err(FlightQueryError::InvalidInput(msg)) => Err(query_error(&FlightQueryError::InvalidInput(msg))),
        Err(err) => Ok(json!({
            "path": Value::Null,
            "reason": err.code(),
            "revision": rev,
            "octree_digest": octree_digest,
            "det": use_det,
        })),
    }
}

/// `nav.flight_status`: inspects the current [`FlightTileCache`], [`FlightCrowd`],
/// [`FlightQueryQueue`], and [`DetFlightView`] state.
pub fn flight_status(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let crowd = world.get_resource::<FlightCrowd>().map(|c| {
        let mut flying = 0usize;
        let mut taking_off = 0usize;
        let mut landing = 0usize;
        let mut arrived = 0usize;
        for a in c.agents() {
            match a.state() {
                FlightAgentState::Flying => flying += 1,
                FlightAgentState::TakingOff => taking_off += 1,
                FlightAgentState::Landing => landing += 1,
                FlightAgentState::Arrived => arrived += 1,
                _ => {}
            }
        }
        let s = c.stats();
        json!({
            "agents": c.len(),
            "flying": flying,
            "taking_off": taking_off,
            "landing": landing,
            "arrived": arrived,
            "handoff_links": c.handoff_links().len(),
            "steps": s.steps,
            "orca_solves": s.orca_solves,
            "takeoffs": s.takeoffs,
            "landings": s.landings,
            "digest": format!("{:016x}", c.state_digest()),
        })
    });

    let queue = world.get_resource::<FlightQueryQueue>().map(|q| {
        json!({
            "pending": q.pending_len(),
            "active": q.active_len(),
            "completed": q.completed_len(),
        })
    });

    let det_view = world.get_resource::<DetFlightView>().map(|v| {
        json!({
            "published": v.octree.is_some(),
            "tick": v.tick,
            "revision": v.octree.as_ref().map(|o| o.revision()),
            "digest": v.octree.as_ref().map(|o| format!("{:016x}", o.content_digest())),
        })
    });

    let Some(cache) = world.get_resource::<FlightTileCache>() else {
        return Ok(json!({
            "built": false,
            "tiles": 0,
            "nodes": 0,
            "leaf_bricks": 0,
            "occupied_voxels": 0,
            "memory_bytes": 0,
            "max_memory_bytes": 0,
            "voxel_size": Value::Null,
            "tile_voxels": Value::Null,
            "agent_radius": Value::Null,
            "revision": 0,
            "digest": Value::Null,
            "bounds": Value::Null,
            "loaded_cells": 0,
            "crowd": crowd,
            "queue": queue,
            "det_view": det_view,
        }));
    };

    let p = cache.params();
    Ok(json!({
        "built": true,
        "tiles": cache.tile_count(),
        "nodes": cache.node_count(),
        "leaf_bricks": cache.leaf_brick_count(),
        "occupied_voxels": cache.occupied_voxel_count(),
        "memory_bytes": cache.memory_bytes(),
        "max_memory_bytes": p.max_memory_bytes,
        "voxel_size": p.voxel_size_mm as f64 * 0.001,
        "tile_voxels": p.tile_voxels,
        "agent_radius": p.agent_radius_mm as f64 * 0.001,
        "revision": cache.revision(),
        "digest": format!("{:016x}", cache.content_digest()),
        "bounds": bounds_json(cache.bounds()),
        "loaded_cells": cache.loaded_cell_count(),
        "crowd": crowd,
        "queue": queue,
        "det_view": det_view,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(err: &RpcError) -> Option<&str> {
        err.data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
    }

    #[test]
    fn dispatched_flight_queries_use_the_latest_published_build() {
        let mut world = World::new();
        // Dispatched mutations timestamp their change log with the current frame.
        world.init_resource::<Time>();
        let mut call = |method, params| {
            crate::dispatch::call_in_process(&mut world, method, params)
                .expect("immediate navigation reply")
                .expect("valid flight request")
        };
        let mut params = json!({
            "bounds_min": [0.0, 0.0, 0.0],
            "bounds_max": [31.0, 31.0, 31.0],
            "publish_det": true
        });
        let sky = call("nav.flight_build", params.clone());
        params["boxes"] = json!([{ "min": [14, 0, 0], "max": [17, 20, 18] }]);
        let wall = call("nav.flight_build", params);
        assert_eq!(sky["tiles"], wall["tiles"]);
        assert_eq!(sky["revision"], wall["revision"]);
        assert_ne!(sky["digest"], wall["digest"]);
        let status = call("nav.flight_status", json!({}));
        assert_eq!(status["det_view"]["digest"], wall["digest"]);

        let mut query = json!({ "from": [4, 8, 6], "to": [28, 8, 6] });
        let live = call("nav.flight_path", query.clone());
        query["det"] = json!(true);
        let published = call("nav.flight_path", query);
        assert_eq!(published["octree_digest"], wall["digest"]);
        assert!(live["path"]["digest"].is_string());
        assert_eq!(published["path"]["digest"], live["path"]["digest"]);
        assert_eq!(published["path"]["waypoints"], live["path"]["waypoints"]);
    }

    #[test]
    fn flight_slice_limits_reject_out_of_range_unsigned_budgets() {
        let mut world = World::new();
        flight_build(
            &mut world,
            &json!({"bounds_min": [0, 0, 0], "bounds_max": [31, 31, 31]}),
        )
        .expect("open tile");
        for budget in [0, 100_001, u64::MAX] {
            let params = json!({"from": [1, 2, 3], "to": [4, 5, 6], "budget_per_step": budget});
            let err = flight_path(&mut world, &params).expect_err("invalid slice budget");
            assert_eq!(err.code, INVALID_PARAMS);
        }
    }

    #[test]
    fn published_queries_honor_each_expansion_slice_without_a_live_cache() {
        let mut world = World::new();
        let built = flight_build(
            &mut world,
            &json!({
                "bounds_min": [0, 0, 0], "bounds_max": [95, 31, 31],
                "tile_voxels": 32, "publish_det": true
            }),
        )
        .expect("three open tiles");
        let mut params = json!({"from": [8, 8, 8], "to": [88, 8, 8], "budget_per_step": 1});
        let live = flight_path(&mut world, &params).expect("sliced live query");
        assert_eq!(live["path"]["slices"], 3);
        world.remove_resource::<FlightTileCache>();
        params["det"] = json!(true);
        let published = flight_path(&mut world, &params).expect("sliced published query");
        assert_eq!(published["octree_digest"], built["digest"]);
        assert_eq!(published["path"]["slices"], published["path"]["expansions"]);
        assert_eq!(published["path"], live["path"]);
    }

    #[test]
    fn flight_build_status_path_and_incremental_rebuild_round_trip() {
        let mut world = World::new();

        // Status before build reports built = false cleanly.
        let empty_status = flight_status(&mut world, &json!({})).expect("status");
        assert_eq!(empty_status["built"], false);

        // Path before build returns nav_flight_no_octree.
        let err = flight_path(
            &mut world,
            &json!({ "from": [4.0, 8.0, 4.0], "to": [56.0, 8.0, 24.0] }),
        )
        .expect_err("no octree yet");
        assert_eq!(reason(&err), Some("nav_flight_no_octree"));

        // Build a 64 x 32 x 32 m scene with a central wall and publish DetFlightView.
        let built = flight_build(
            &mut world,
            &json!({
                "boxes": [
                    { "min": [0.0, 0.0, 0.0], "max": [64.0, 1.0, 32.0] },
                    { "min": [28.0, 1.0, 0.0], "max": [34.0, 16.0, 22.0] }
                ],
                "voxel_size": 1.0,
                "tile_voxels": 32,
                "agent_radius": 0.5,
                "bounds_min": [0.0, 0.0, 0.0],
                "bounds_max": [63.0, 31.0, 31.0],
                "threads": 2,
                "publish_det": true
            }),
        )
        .expect("build");
        assert_eq!(built["mode"], "full");
        assert_eq!(built["tiles"], 2);
        assert!(built["memory_bytes"].as_u64().expect("mem") > 0);

        let status = flight_status(&mut world, &json!({})).expect("status");
        assert_eq!(status["built"], true);
        assert_eq!(status["tiles"], 2);
        assert_eq!(status["det_view"]["published"], true);

        // Query with ceiling, no-fly cylinder, and time-sliced budget_per_step.
        let path_reply = flight_path(
            &mut world,
            &json!({
                "from": [6.0, 8.0, 8.0],
                "to": [58.0, 8.0, 8.0],
                "min_altitude": 3.0,
                "max_altitude": 14.0,
                "no_fly": [
                    { "shape": "sphere", "center": [44.0, 8.0, 26.0], "radius": 2.0 }
                ],
                "budget_per_step": 16
            }),
        )
        .expect("path");
        let path_obj = path_reply["path"].as_object().expect("valid path");
        assert!(path_obj["length"].as_f64().expect("len") > 50.0);
        assert!(path_obj["slices"].as_u64().expect("slices") >= 1);

        // DetFlightView query matches the same digest bit for bit.
        let det_reply = flight_path(
            &mut world,
            &json!({
                "from": [6.0, 8.0, 8.0],
                "to": [58.0, 8.0, 8.0],
                "min_altitude": 3.0,
                "max_altitude": 14.0,
                "no_fly": [
                    { "shape": "sphere", "center": [44.0, 8.0, 26.0], "radius": 2.0 }
                ],
                "det": true
            }),
        )
        .expect("det path");
        assert_eq!(det_reply["det"], true);
        assert_eq!(det_reply["path"]["digest"], path_reply["path"]["digest"]);

        // Incremental region rebuild clears the wall.
        let reg = flight_build(
            &mut world,
            &json!({
                "region": { "min": [28.0, 1.0, 0.0], "max": [34.0, 16.0, 22.0] },
                "boxes": [
                    { "min": [0.0, 0.0, 0.0], "max": [64.0, 1.0, 32.0] }
                ]
            }),
        )
        .expect("region rebuild");
        assert_eq!(reg["mode"], "region");
        assert!(!reg["rebuilt_tiles"].as_array().expect("rebuilt").is_empty());
        assert_ne!(reg["digest"], built["digest"]);
    }
}
