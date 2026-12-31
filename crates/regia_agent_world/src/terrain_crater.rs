// SPDX-License-Identifier: MPL-2.0
//! Runtime impact crater deformation on the agent protocol (ADR-15936,
//! `book/agents/terrain-crater.md`):
//! - `terrain.carve_crater`: carve a parameterized bowl + raised rim + ejecta blanket crater into
//!   the first `Terrain`, updating heightfield, painted material weights, scorch marks, scatter
//!   foliage removal/radial blowdown, grass clearing, collision chunks, and navigation.
//! - `terrain.crater_state`: inspect active crater queue, recorded craters, side effects, digest,
//!   and chunked collider sync statistics.
//! - `terrain.save_crater_state`: atomically serialize the aftermath state (`RGCR` v1) under the
//!   project root so a demo or fresh session can reload identically.
//! - `terrain.load_crater_state`: restore a saved aftermath state onto the first `Terrain`.

use regia_app::prelude::*;
use regia_framework::terrain_collider::{RuntimeTerrainCollider, flush_terrain_collider};
use regia_terrain::{
    AppliedCraterRecord, BuriedBodyPose, CraterError, ImpactCraterParams, MAX_CRATER_SAMPLES_PER_FRAME,
    MAX_CRATER_STATE_BYTES, Terrain, TerrainCraterState, TerrainCraters, TerrainPaint, apply_crater_state,
    carve_crater_immediate,
};
use serde_json::{Map, Value, json};

use crate::params::{check_known_and_types, opt_array, opt_bool, opt_f64, opt_object, opt_str, opt_u64};
use crate::protocol::{self, RpcError};
use crate::terrain_runtime::{first_terrain, no_terrain};

const HINT: &str = "see book/agents/terrain-crater.md";

fn coded(code: i64, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, reason, message, HINT)
}

fn crater_error(e: &CraterError) -> RpcError {
    let code = match e {
        CraterError::TooMany | CraterError::CarveInProgress { .. } => protocol::RATE_LIMITED,
        _ => protocol::INVALID_PARAMS,
    };
    coded(code, e.code(), e.to_string())
}

fn read_f32_array<const N: usize>(
    arr: &[Value],
    field: &str,
    reason: Option<&str>,
) -> Result<[f32; N], RpcError> {
    if arr.len() != N {
        let msg = format!("`{field}` must have exactly {N} finite numbers");
        return Err(match reason {
            Some(r) => coded(protocol::INVALID_PARAMS, r, msg),
            None => RpcError::invalid_params(msg),
        });
    }
    let mut out = [0.0f32; N];
    for (slot, item) in out.iter_mut().zip(arr.iter()) {
        let Some(v) = item.as_f64() else {
            let msg = format!("`{field}` elements must be numbers");
            return Err(match reason {
                Some(r) => coded(protocol::INVALID_PARAMS, r, msg),
                None => RpcError::invalid_params(msg),
            });
        };
        let f = v as f32;
        if !f.is_finite() {
            let msg = format!("`{field}` elements must be finite");
            return Err(match reason {
                Some(r) => coded(protocol::INVALID_PARAMS, r, msg),
                None => RpcError::invalid_params(msg),
            });
        }
        *slot = f;
    }
    Ok(out)
}

struct BuriedBodyRequest {
    size_m: [f32; 3],
    burial_fraction: f32,
    pitch_rad: f32,
    roll_rad: f32,
    yaw_rad: f32,
}

fn parse_buried_body(map: &Map<String, Value>) -> Result<BuriedBodyRequest, RpcError> {
    const ALLOWED: &[&str] = &["size_m", "burial_fraction", "pitch_rad", "roll_rad", "yaw_rad"];
    if let Some(unknown) = map.keys().find(|k| !ALLOWED.contains(&k.as_str())) {
        return Err(RpcError::invalid_params(format!(
            "`buried_body` has no field `{unknown}`"
        )));
    }
    let size_arr = opt_array(map, "size_m")?.ok_or_else(|| {
        RpcError::invalid_params("`buried_body.size_m` ([length, width, height] in meters) is required")
    })?;
    let size_m = read_f32_array::<3>(size_arr, "buried_body.size_m", None)?;
    if size_m.iter().any(|&v| v <= 0.0) {
        return Err(RpcError::invalid_params(
            "`buried_body.size_m` dimensions must all be > 0",
        ));
    }
    let burial_fraction = opt_f64(map, "burial_fraction")?.unwrap_or(0.5) as f32;
    if !burial_fraction.is_finite() || !(0.0..=1.0).contains(&burial_fraction) {
        return Err(RpcError::invalid_params(
            "`buried_body.burial_fraction` must be in 0..=1",
        ));
    }
    let pitch_rad = opt_f64(map, "pitch_rad")?.unwrap_or(0.0) as f32;
    let roll_rad = opt_f64(map, "roll_rad")?.unwrap_or(0.0) as f32;
    let yaw_rad = opt_f64(map, "yaw_rad")?.unwrap_or(0.0) as f32;
    if !pitch_rad.is_finite() || !roll_rad.is_finite() || !yaw_rad.is_finite() {
        return Err(RpcError::invalid_params(
            "`buried_body` angles must be finite numbers",
        ));
    }
    Ok(BuriedBodyRequest {
        size_m,
        burial_fraction,
        pitch_rad,
        roll_rad,
        yaw_rad,
    })
}

fn parse_crater_params(params: &Value) -> Result<ImpactCraterParams, RpcError> {
    let center_arr = opt_array(params, "center")?.ok_or_else(|| {
        RpcError::invalid_params("`center` ([x, z] world coordinates in meters) is required")
    })?;
    let center = read_f32_array::<2>(center_arr, "center", Some("crater_bad_center"))?;

    let diameter_m = opt_f64(params, "diameter_m")?;
    let radius_m = opt_f64(params, "radius_m")?;
    let diameter = match (diameter_m, radius_m) {
        (Some(_), Some(_)) => {
            return Err(RpcError::invalid_params(
                "pass `diameter_m` or `radius_m`, not both",
            ));
        }
        (Some(d), None) => d as f32,
        (None, Some(r)) => (r * 2.0) as f32,
        (None, None) => {
            return Err(RpcError::invalid_params("pass `diameter_m` or `radius_m`"));
        }
    };

    let mut crater = ImpactCraterParams::from_diameter(center, diameter);
    if let Some(v) = opt_f64(params, "depth_m")? {
        crater.depth_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "rim_height_m")? {
        crater.rim_height_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "ejecta_extent")? {
        crater.ejecta_extent = v as f32;
    }
    if let Some(v) = opt_f64(params, "ejecta_falloff")? {
        crater.ejecta_falloff = v as f32;
    }
    if let Some(v) = opt_f64(params, "central_peak_m")? {
        crater.central_peak_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "central_peak_radius_frac")? {
        crater.central_peak_radius_frac = v as f32;
    }
    if let Some(v) = opt_f64(params, "rim_noise_amplitude")? {
        crater.rim_noise_amplitude = v as f32;
    }
    if let Some(v) = opt_u64(params, "seed")? {
        crater.seed = v;
    }
    if let Some(v) = opt_f64(params, "scorch_radius_m")? {
        crater.scorch_radius_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "scorch_strength")? {
        crater.scorch_strength = v as f32;
    }
    if let Some(v) = opt_u64(params, "crater_material_layer")? {
        let idx = u32::try_from(v).map_err(|_| {
            coded(
                protocol::INVALID_PARAMS,
                "crater_bad_material",
                "layer out of range",
            )
        })?;
        crater.crater_material_layer = Some(idx);
    }
    if let Some(v) = opt_f64(params, "crater_material_radius_m")? {
        crater.crater_material_radius_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "crater_material_strength")? {
        crater.crater_material_strength = v as f32;
    }
    if let Some(v) = opt_u64(params, "ejecta_material_layer")? {
        let idx = u32::try_from(v).map_err(|_| {
            coded(
                protocol::INVALID_PARAMS,
                "crater_bad_material",
                "layer out of range",
            )
        })?;
        crater.ejecta_material_layer = Some(idx);
    }
    if let Some(v) = opt_f64(params, "ejecta_material_radius_m")? {
        crater.ejecta_material_radius_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "ejecta_material_strength")? {
        crater.ejecta_material_strength = v as f32;
    }
    if let Some(v) = opt_f64(params, "foliage_clear_radius_m")? {
        crater.foliage_clear_radius_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "foliage_blowdown_radius_m")? {
        crater.foliage_blowdown_radius_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "foliage_blowdown_full_frac")? {
        crater.foliage_blowdown_full_frac = v as f32;
    }
    if let Some(v) = opt_f64(params, "foliage_blowdown_tilt_rad")? {
        crater.foliage_blowdown_tilt_rad = v as f32;
    }
    if let Some(v) = opt_f64(params, "foliage_blowdown_sink")? {
        crater.foliage_blowdown_sink = v as f32;
    }
    if let Some(v) = opt_f64(params, "grass_clear_radius_m")? {
        crater.grass_clear_radius_m = v as f32;
    }
    if let Some(v) = opt_f64(params, "grass_feather_m")? {
        crater.grass_feather_m = v as f32;
    }

    crater.validate().map_err(|e| crater_error(&e))?;
    Ok(crater)
}

fn rect_json(rect: [u32; 4]) -> Value {
    json!({
        "col_start": rect[0],
        "row_start": rect[1],
        "col_end": rect[2],
        "row_end": rect[3],
    })
}

fn record_json(rec: &AppliedCraterRecord) -> Value {
    json!({
        "id": rec.id,
        "center": rec.params.center,
        "radius_m": rec.params.radius_m,
        "diameter_m": rec.params.diameter_m(),
        "depth_m": rec.params.depth_m,
        "rim_height_m": rec.params.rim_height_m,
        "pre_impact_y": rec.pre_impact_y,
        "floor_y": rec.floor_y,
        "rim_y": rec.rim_y,
        "rect": rect_json(rec.rect),
    })
}

fn buried_pose_json(pose: &BuriedBodyPose) -> Value {
    json!({
        "translation": pose.translation,
        "rotation": pose.rotation,
        "body_size_m": pose.body_size_m,
        "burial_fraction": pose.burial_fraction,
        "crater_floor_y": pose.crater_floor_y,
        "body_bottom_y": pose.body_bottom_y,
        "body_top_y": pose.body_top_y,
        "protruding_height_m": pose.protruding_height_m,
    })
}

fn state_summary_json(state: &TerrainCraterState) -> Value {
    json!({
        "version": state.version,
        "craters": state.craters.len(),
        "height_patches": state.height_patches.len(),
        "paint_patches": state.paint_patches.len(),
        "scorches": state.scorches.marks.len(),
        "foliage_zones": state.foliage_zones.len(),
        "grass_clears": state.grass_clears.len(),
        "digest": format!("{:016x}", state.digest()),
    })
}

/// `terrain.carve_crater`: carves a parameterized impact crater into the first `Terrain`.
pub fn carve_crater(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.carve_crater", params, &[])?;
    let crater = parse_crater_params(params)?;
    let samples_per_frame = match opt_u64(params, "samples_per_frame")? {
        Some(n) => {
            let v = u32::try_from(n)
                .ok()
                .filter(|v| (1..=MAX_CRATER_SAMPLES_PER_FRAME).contains(v));
            Some(v.ok_or_else(|| {
                RpcError::invalid_params(format!(
                    "`samples_per_frame` must be in 1..={MAX_CRATER_SAMPLES_PER_FRAME}"
                ))
            })?)
        }
        None => None,
    };
    let immediate = opt_bool(params, "immediate")?.unwrap_or(false);
    let dry_run = opt_bool(params, "dry_run")?.unwrap_or(false);
    let buried_req = match opt_object(params, "buried_body")? {
        Some(obj) => Some(parse_buried_body(obj)?),
        None => None,
    };

    let entity = first_terrain(world).ok_or_else(no_terrain)?;

    // Validate material layer indices against the terrain's layer count before any mutation.
    let (rect_arr, pre_impact_y, predicted_floor_y, rim_y, estimated_samples) = {
        let terrain = world.get::<Terrain>(entity).ok_or_else(no_terrain)?;
        let layer_count = terrain.layers.count();
        for (name, layer) in [
            ("crater_material_layer", crater.crater_material_layer),
            ("ejecta_material_layer", crater.ejecta_material_layer),
        ] {
            if let Some(idx) = layer
                && idx as usize >= layer_count
            {
                return Err(crater_error(&CraterError::BadMaterial(format!(
                    "{name} {idx} out of range for terrain with {layer_count} layers"
                ))));
            }
        }
        let rect = crater.dirty_rect(&terrain.map);
        let pre_y = terrain.map.sample_bilinear(crater.center[0], crater.center[1]);
        let floor_y = pre_y - crater.depth_m + crater.central_peak_m;
        let rim_y = pre_y + crater.rim_height_m;
        let samples = u64::from(rect.col_end.saturating_sub(rect.col_start))
            * u64::from(rect.row_end.saturating_sub(rect.row_start));
        (
            [rect.col_start, rect.row_start, rect.col_end, rect.row_end],
            pre_y,
            floor_y,
            rim_y,
            samples,
        )
    };

    let current_budget = samples_per_frame.unwrap_or_else(|| {
        world.get_resource::<TerrainCraters>().map_or(
            regia_terrain::DEFAULT_CRATER_SAMPLES_PER_FRAME,
            TerrainCraters::samples_per_frame,
        )
    });
    let estimated_frames = if immediate {
        1
    } else if estimated_samples == 0 {
        0
    } else {
        estimated_samples.div_ceil(u64::from(current_budget.max(1)))
    };

    if dry_run {
        let buried_pose = buried_req.as_ref().map(|req| {
            buried_pose_json(&crater.buried_body_pose(
                predicted_floor_y,
                req.size_m,
                req.burial_fraction,
                req.pitch_rad,
                req.roll_rad,
                req.yaw_rad,
            ))
        });
        return Ok(json!({
            "applied": false,
            "dry_run": true,
            "immediate": immediate,
            "center": crater.center,
            "radius_m": crater.radius_m,
            "diameter_m": crater.diameter_m(),
            "height_reach_m": crater.height_reach_m(),
            "depth_m": crater.depth_m,
            "rim_height_m": crater.rim_height_m,
            "pre_impact_y": pre_impact_y,
            "floor_y": predicted_floor_y,
            "rim_y": rim_y,
            "rect": rect_json(rect_arr),
            "estimated_samples": estimated_samples,
            "samples_per_frame": current_budget,
            "estimated_frames": estimated_frames,
            "buried_body_pose": buried_pose,
        }));
    }

    if !world.contains_resource::<TerrainCraters>() {
        world.insert_resource(TerrainCraters::default());
    }
    if let Some(budget) = samples_per_frame {
        world
            .resource_mut::<TerrainCraters>()
            .set_samples_per_frame(budget);
    }

    let record = if immediate {
        let rec = carve_crater_immediate(world, crater).map_err(|e| crater_error(&e))?;
        if world.contains_resource::<RuntimeTerrainCollider>() {
            flush_terrain_collider(world);
        }
        rec
    } else {
        world.resource_scope(|world, mut craters: Mut<TerrainCraters>| {
            let terrain = world.get::<Terrain>(entity).ok_or_else(no_terrain)?;
            craters.enqueue(terrain, crater).map_err(|e| crater_error(&e))
        })?
    };

    let floor_y = if immediate {
        world.get::<Terrain>(entity).map_or(record.floor_y, |t| {
            t.map.sample_bilinear(crater.center[0], crater.center[1])
        })
    } else {
        record.floor_y
    };
    let buried_pose = buried_req.as_ref().map(|req| {
        buried_pose_json(&crater.buried_body_pose(
            floor_y,
            req.size_m,
            req.burial_fraction,
            req.pitch_rad,
            req.roll_rad,
            req.yaw_rad,
        ))
    });

    let craters = world.resource::<TerrainCraters>();
    Ok(json!({
        "applied": true,
        "dry_run": false,
        "immediate": immediate,
        "id": record.id,
        "center": crater.center,
        "radius_m": crater.radius_m,
        "diameter_m": crater.diameter_m(),
        "height_reach_m": crater.height_reach_m(),
        "depth_m": crater.depth_m,
        "rim_height_m": crater.rim_height_m,
        "pre_impact_y": record.pre_impact_y,
        "floor_y": floor_y,
        "rim_y": record.rim_y,
        "rect": rect_json(record.rect),
        "estimated_samples": estimated_samples,
        "samples_per_frame": craters.samples_per_frame(),
        "estimated_frames": estimated_frames,
        "pending_craters": craters.pending_craters(),
        "pending_samples": craters.pending_samples(),
        "buried_body_pose": buried_pose,
    }))
}

/// `terrain.crater_state`: read-only inspection of active craters, side effects, and collider sync.
pub fn crater_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.crater_state", params, &[])?;
    let entity = first_terrain(world);
    let collider = world.get_resource::<RuntimeTerrainCollider>().map(|c| {
        let stats = c.stats();
        json!({
            "synced": c.is_synced(),
            "chunks_total": stats.chunks_total,
            "chunks_dirty": stats.chunks_dirty,
            "chunks_rebuilt_last_frame": stats.chunks_rebuilt_last_frame,
            "chunks_rebuilt_total": stats.chunks_rebuilt_total,
            "generation": stats.generation,
        })
    });

    let Some(craters) = world.get_resource::<TerrainCraters>() else {
        return Ok(json!({
            "has_terrain": entity.is_some(),
            "has_craters_resource": false,
            "idle": true,
            "pending_craters": 0,
            "pending_samples": 0,
            "samples_per_frame": regia_terrain::DEFAULT_CRATER_SAMPLES_PER_FRAME,
            "last_frame_samples": 0,
            "craters": [],
            "scorch_count": 0,
            "foliage_zone_count": 0,
            "grass_clear_count": 0,
            "digest": Value::Null,
            "collider": collider,
        }));
    };

    let records: Vec<Value> = craters.records().iter().map(record_json).collect();
    let digest = if craters.is_idle()
        && let Some(e) = entity
        && let Some(terrain) = world.get::<Terrain>(e)
    {
        let paint = world.get::<TerrainPaint>(e).map(|p| &p.0);
        craters
            .snapshot_state(terrain, paint)
            .ok()
            .map(|s| format!("{:016x}", s.digest()))
    } else {
        None
    };

    Ok(json!({
        "has_terrain": entity.is_some(),
        "has_craters_resource": true,
        "idle": craters.is_idle(),
        "pending_craters": craters.pending_craters(),
        "pending_samples": craters.pending_samples(),
        "samples_per_frame": craters.samples_per_frame(),
        "last_frame_samples": craters.last_frame_samples(),
        "craters": records,
        "scorch_count": craters.scorches().marks.len(),
        "foliage_zone_count": craters.foliage_zones().len(),
        "grass_clear_count": craters.grass_clears().len(),
        "digest": digest,
        "collider": collider,
    }))
}

/// `terrain.save_crater_state`: writes the aftermath state (`RGCR` v1) atomically under the project root.
pub fn save_crater_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.save_crater_state", params, &[])?;
    let path = opt_str(params, "path")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`path` (relative to the project root) is required"))?;
    let file = crate::req_path::project_path(world, "path", path)?;
    let entity = first_terrain(world).ok_or_else(no_terrain)?;

    let state = {
        let terrain = world.get::<Terrain>(entity).ok_or_else(no_terrain)?;
        let paint = world.get::<TerrainPaint>(entity).map(|p| &p.0);
        match world.get_resource::<TerrainCraters>() {
            Some(craters) => craters.snapshot_state(terrain, paint),
            None => TerrainCraters::default().snapshot_state(terrain, paint),
        }
        .map_err(|e| crater_error(&e))?
    };

    let bytes = state.to_bytes().map_err(|e| crater_error(&e))?;
    crate::bake_export::write_atomic(&file, &bytes).map_err(|e| {
        coded(
            protocol::INTERNAL_ERROR,
            "crater_state_write",
            format!("{path}: {e}"),
        )
    })?;

    let mut out = state_summary_json(&state);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("path".into(), json!(path));
        obj.insert("bytes".into(), json!(bytes.len()));
    }
    Ok(out)
}

/// `terrain.load_crater_state`: restores a saved aftermath state (`RGCR` v1) onto the first `Terrain`.
pub fn load_crater_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.load_crater_state", params, &[])?;
    let path = opt_str(params, "path")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`path` (relative to the project root) is required"))?;
    let immediate = opt_bool(params, "immediate")?.unwrap_or(true);
    let file = crate::req_path::project_path(world, "path", path)?;

    let meta = std::fs::metadata(&file)
        .map_err(|e| coded(protocol::NOT_FOUND, "crater_state_read", format!("{path}: {e}")))?;
    if meta.len() > MAX_CRATER_STATE_BYTES {
        return Err(coded(
            protocol::INVALID_PARAMS,
            "crater_state_decode",
            format!(
                "{path}: {} bytes exceeds limit ({MAX_CRATER_STATE_BYTES})",
                meta.len()
            ),
        ));
    }
    let bytes = crate::req_path::read_file_capped(&file, MAX_CRATER_STATE_BYTES)
        .map_err(|e| coded(protocol::NOT_FOUND, "crater_state_read", format!("{path}: {e}")))?;
    let state = TerrainCraterState::from_bytes(&bytes).map_err(|e| crater_error(&e))?;

    let _entity = first_terrain(world).ok_or_else(no_terrain)?;
    if !world.contains_resource::<TerrainCraters>() {
        world.insert_resource(TerrainCraters::default());
    }
    apply_crater_state(world, &state, immediate).map_err(|e| crater_error(&e))?;
    if immediate && world.contains_resource::<RuntimeTerrainCollider>() {
        flush_terrain_collider(world);
    }

    let mut out = state_summary_json(&state);
    if let Some(obj) = out.as_object_mut() {
        obj.insert("path".into(), json!(path));
        obj.insert("bytes".into(), json!(bytes.len()));
        obj.insert("immediate".into(), json!(immediate));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::{
        CdlodConfig, LayerWeightMap, MinMaxPyramid, TerrainHeightPatches, TerrainLayers, TerrainMap,
    };

    fn world_with_terrain(root: &std::path::Path) -> (World, Entity) {
        let mut world = World::new();
        world.insert_resource(crate::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        world.insert_resource(TerrainCraters::default());
        world.insert_resource(TerrainHeightPatches::default());
        world.init_resource::<Messages<regia_terrain::TerrainHeightsChanged>>();
        let map = TerrainMap::from_heights(129, 129, vec![0.0; 129 * 129], 256.0, 100.0, -50.0).expect("map");
        let map = TerrainMap::new(&map.to_heightfield(), 256.0, 100.0, -50.0).expect("quantized map");
        let minmax = MinMaxPyramid::build(&map, 2).expect("pyramid");
        let paint = LayerWeightMap::new(129, 129, 3).expect("paint");
        let mut layers = TerrainLayers::default();
        while layers.count() < 3 {
            layers.layers.push(regia_terrain::LayerDesc::ground());
        }
        let entity = world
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
        (world, entity)
    }

    fn reason(err: &RpcError) -> &str {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    #[test]
    fn carve_dry_run_buried_body_and_save_reload_round_trip() {
        let root = regia_test_utils::unique_temp_dir("agent_terrain_crater_rt");
        let (mut world, entity) = world_with_terrain(&root);
        let pre_center_bits = world
            .get::<Terrain>(entity)
            .expect("t")
            .map
            .sample_bilinear(0.0, 0.0)
            .to_bits();

        let dry = carve_crater(
            &mut world,
            &json!({
                "center": [0.0, 0.0],
                "diameter_m": 90.0,
                "dry_run": true,
                "buried_body": { "size_m": [13.0, 4.7, 5.5], "burial_fraction": 0.5 }
            }),
        )
        .expect("dry run");
        assert_eq!(dry["applied"], false);
        assert_eq!(dry["diameter_m"], 90.0);
        assert!(
            dry["buried_body_pose"]["protruding_height_m"]
                .as_f64()
                .expect("h")
                > 2.7
        );
        assert_eq!(
            world
                .get::<Terrain>(entity)
                .expect("t")
                .map
                .sample_bilinear(0.0, 0.0)
                .to_bits(),
            pre_center_bits,
            "dry_run must not mutate terrain"
        );

        let carved = carve_crater(
            &mut world,
            &json!({
                "center": [0.0, 0.0],
                "diameter_m": 90.0,
                "crater_material_layer": 1,
                "ejecta_material_layer": 2,
                "immediate": true,
                "buried_body": { "size_m": [13.0, 4.7, 5.5], "burial_fraction": 0.5 }
            }),
        )
        .expect("carve");
        assert_eq!(carved["applied"], true);
        assert_eq!(carved["pending_craters"], 0);
        assert!(
            world
                .get::<Terrain>(entity)
                .expect("t")
                .map
                .sample_bilinear(0.0, 0.0)
                < -15.0
        );

        let st = crater_state(&mut world, &json!({})).expect("state");
        assert_eq!(st["idle"], true);
        assert_eq!(st["craters"].as_array().expect("craters").len(), 1);
        let digest = st["digest"].as_str().expect("digest").to_owned();

        let saved =
            save_crater_state(&mut world, &json!({ "path": "aftermath/impact.crater.bin" })).expect("save");
        assert_eq!(saved["digest"], digest);
        assert!(root.join("aftermath/impact.crater.bin").is_file());

        // Reload into a fresh world and confirm bit-for-bit identical digest and heights.
        let (mut fresh, fe) = world_with_terrain(&root);
        let loaded =
            load_crater_state(&mut fresh, &json!({ "path": "aftermath/impact.crater.bin" })).expect("load");
        assert_eq!(loaded["digest"], digest);
        assert_eq!(
            fresh.get::<Terrain>(fe).expect("t").map.heights(),
            world.get::<Terrain>(entity).expect("t").map.heights()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn errors_and_path_confinement_return_stable_codes() {
        let root = regia_test_utils::unique_temp_dir("agent_terrain_crater_err");
        let (mut world, _) = world_with_terrain(&root);

        assert_eq!(
            reason(
                &carve_crater(&mut world, &json!({ "center": [0.0, 0.0], "diameter_m": -5.0 }))
                    .expect_err("neg")
            ),
            "crater_bad_radius"
        );
        assert_eq!(
            reason(
                &carve_crater(&mut world, &json!({ "center": [0.0], "diameter_m": 20.0 }))
                    .expect_err("center")
            ),
            "crater_bad_center"
        );
        assert_eq!(
            reason(
                &carve_crater(
                    &mut world,
                    &json!({ "center": [0.0, 0.0], "diameter_m": 20.0, "crater_material_layer": 7 })
                )
                .expect_err("layer")
            ),
            "crater_bad_material"
        );
        assert!(
            carve_crater(&mut world, &json!({ "center": [0.0, 0.0], "diameter_m": "90" })).is_err(),
            "wrong type refused"
        );
        assert!(
            save_crater_state(&mut world, &json!({ "path": "../escape.bin" })).is_err(),
            "path traversal refused"
        );
        assert_eq!(
            reason(&load_crater_state(&mut world, &json!({ "path": "missing.bin" })).expect_err("missing")),
            "crater_state_read"
        );
        std::fs::write(root.join("junk.bin"), b"not_a_crater").expect("write");
        assert_eq!(
            reason(&load_crater_state(&mut world, &json!({ "path": "junk.bin" })).expect_err("junk")),
            "crater_state_decode"
        );

        // Saving while a non-immediate crater is still queued returns crater_carve_in_progress.
        carve_crater(
            &mut world,
            &json!({ "center": [0.0, 0.0], "diameter_m": 40.0, "immediate": false }),
        )
        .expect("queue");
        assert_eq!(
            reason(&save_crater_state(&mut world, &json!({ "path": "mid.bin" })).expect_err("mid-carve")),
            "crater_carve_in_progress"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A pipe under the project root has no writer: opening it would never return.
    #[cfg(unix)]
    #[test]
    fn a_pipe_for_a_crater_state_is_refused() {
        let code = crate::req_path::pipes::answers(|| {
            let root = regia_test_utils::unique_temp_dir("agent_terrain_crater_pipe");
            let (mut world, _) = world_with_terrain(&root);
            crate::req_path::pipes::pipe(&root.join("pipe.bin"));
            let error = load_crater_state(&mut world, &json!({ "path": "pipe.bin" })).expect_err("a pipe");
            reason(&error).to_owned()
        });
        assert_eq!(code.as_deref(), Some("crater_state_read"));
    }
}
