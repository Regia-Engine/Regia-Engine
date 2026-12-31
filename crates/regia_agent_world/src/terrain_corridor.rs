// SPDX-License-Identifier: MPL-2.0
//! Spline cut-and-fill corridor agent methods (`docs/specs/82-terrain-editing.md` § 16,
//! `book/agents/terrain-corridor.md`, ADR-16089): `terrain.corridor_preview`,
//! `terrain.corridor_apply`, and `terrain.corridor_volumes`.

use regia_app::prelude::*;
use regia_core::math::{Affine3A, Vec3};
use regia_procgen::road_corridor::{
    RoadCorridorError, RoadCorridorRequest, apply_road_corridor_to_world, preview_road_corridor_in_world,
};
use regia_scene::spline::Spline;
use regia_scene::{GlobalTransform, Transform};
use regia_terrain::{
    BankKind, CORRIDOR_FORMAT_VERSION, ClampKind, ClampedStation, CorridorApplyOptions, CorridorError,
    CorridorEvaluation, CorridorJunction, CorridorProfile, CorridorVolumes, apply_corridor_to_world,
    preview_corridor_in_world,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const HINT: &str = "see book/agents/terrain-corridor.md";

fn map_corridor_err(err: &CorridorError) -> RpcError {
    let jsonrpc = match err {
        CorridorError::EditLayer(e) => return crate::terrain_edit_layers::layer_error(e),
        CorridorError::MaskIo(_) => protocol::INTERNAL_ERROR,
        _ => protocol::INVALID_PARAMS,
    };
    RpcError::new(jsonrpc, err.code(), err.to_string(), HINT)
}

fn map_road_corridor_err(err: &RoadCorridorError) -> RpcError {
    match err {
        RoadCorridorError::Corridor(e) => map_corridor_err(e),
        RoadCorridorError::RoadAssetMissing { .. }
        | RoadCorridorError::RoadEntityNotFound { .. }
        | RoadCorridorError::NoMatchingRoadSplines { .. } => {
            RpcError::new(protocol::NOT_FOUND, err.code(), err.to_string(), HINT)
        }
        RoadCorridorError::NoProjectRoot { .. }
        | RoadCorridorError::InvalidRoadAssetPath { .. }
        | RoadCorridorError::RoadAssetParse { .. } => {
            RpcError::new(protocol::INVALID_PARAMS, err.code(), err.to_string(), HINT)
        }
    }
}

enum CorridorSourceInput {
    Spline(Spline, Option<Affine3A>),
    Road(Box<RoadCorridorRequest>),
}

fn parse_station_range(params: &Value) -> Result<Option<[f64; 2]>, RpcError> {
    let Some(arr) = crate::params::opt_array(params, "station_range_m")? else {
        return Ok(None);
    };
    if arr.len() != 2 {
        return Err(RpcError::invalid_params(
            "`station_range_m` must be a 2-element array [start_m, end_m]",
        ));
    }
    let start = arr[0]
        .as_f64()
        .ok_or_else(|| RpcError::invalid_params("`station_range_m[0]` must be a number"))?;
    let end = arr[1]
        .as_f64()
        .ok_or_else(|| RpcError::invalid_params("`station_range_m[1]` must be a number"))?;
    Ok(Some([start, end]))
}

fn source_from_params(
    world: &World,
    params: &Value,
    profile: CorridorProfile,
) -> Result<CorridorSourceInput, RpcError> {
    let entity_bits = crate::params::opt_u64(params, "spline_entity")?;
    let points_val = crate::params::opt_array(params, "points")?;
    let road_asset = crate::params::opt_str(params, "road_asset")?.map(str::to_owned);
    let road_entity_bits = crate::params::opt_u64(params, "road_entity")?;
    let road_entities_val = crate::params::opt_array(params, "road_entities")?;
    let road_name = crate::params::opt_str(params, "road_name")?.map(str::to_owned);
    let station_range_m = parse_station_range(params)?;
    let include_connected_roads =
        crate::params::opt_bool(params, "include_connected_roads")?.unwrap_or(false);

    let has_spline_input = entity_bits.is_some() || points_val.is_some();
    let has_explicit_road = road_asset.is_some()
        || road_entity_bits.is_some()
        || road_entities_val.is_some()
        || road_name.is_some();

    if has_spline_input && has_explicit_road {
        return Err(RpcError::invalid_params(
            "pass either spline input (`spline_entity`/`points`) or road reference (`road_asset`/`road_entity`/`road_entities`), not both",
        ));
    }
    if road_entity_bits.is_some() && road_entities_val.is_some() {
        return Err(RpcError::invalid_params(
            "pass either `road_entity` or `road_entities`, not both",
        ));
    }

    if has_explicit_road || (!has_spline_input && profile.source_road.is_some()) {
        let mut road_entities = Vec::new();
        if let Some(bits) = road_entity_bits {
            let ent = Entity::try_from_bits(bits).ok_or_else(|| {
                RpcError::new(
                    protocol::NOT_FOUND,
                    "corridor_road_entity_not_found",
                    format!("{bits} is not a valid entity id"),
                    HINT,
                )
            })?;
            road_entities.push(ent);
        }
        if let Some(arr) = road_entities_val {
            if arr.is_empty() {
                return Err(RpcError::invalid_params("`road_entities` must not be empty"));
            }
            for (i, item) in arr.iter().enumerate() {
                let bits = item.as_u64().ok_or_else(|| {
                    RpcError::invalid_params(format!("`road_entities[{i}]` must be an integer entity id"))
                })?;
                let ent = Entity::try_from_bits(bits).ok_or_else(|| {
                    RpcError::new(
                        protocol::NOT_FOUND,
                        "corridor_road_entity_not_found",
                        format!("{bits} is not a valid entity id"),
                        HINT,
                    )
                })?;
                road_entities.push(ent);
            }
        }
        return Ok(CorridorSourceInput::Road(Box::new(RoadCorridorRequest {
            profile,
            road_asset,
            road_entities,
            road_name,
            station_range_m,
            include_connected_roads,
        })));
    }

    let (spline, tf) = spline_from_params(world, params)?;
    Ok(CorridorSourceInput::Spline(spline, tf))
}

fn project_root_of(world: &World) -> Option<std::path::PathBuf> {
    world
        .get_resource::<regia_asset::AssetServer>()
        .map(|s| s.project_root().to_path_buf())
}

fn junctions_json(junctions: &[CorridorJunction]) -> Vec<Value> {
    junctions
        .iter()
        .map(|j| {
            json!({
                "center_xz": j.center_xz,
                "elevation_y": j.elevation_y,
                "core_radius_m": j.core_radius_m,
                "branch_indices": j.branch_indices,
                "max_bed_step_m": j.max_bed_step_m,
                "max_excess_step_m": j.max_excess_step_m,
            })
        })
        .collect()
}

fn spline_from_params(world: &World, params: &Value) -> Result<(Spline, Option<Affine3A>), RpcError> {
    let entity_bits = crate::params::opt_u64(params, "spline_entity")?;
    let points_val = crate::params::opt_array(params, "points")?;
    let closed = crate::params::opt_bool(params, "closed")?.unwrap_or(false);
    match (entity_bits, points_val) {
        (Some(_), Some(_)) => Err(RpcError::invalid_params(
            "pass either `spline_entity` or `points`, not both",
        )),
        (None, None) => Err(RpcError::invalid_params(
            "either `spline_entity` or `points` is required",
        )),
        (Some(bits), None) => {
            let ent = Entity::try_from_bits(bits).ok_or_else(|| {
                RpcError::new(
                    protocol::NOT_FOUND,
                    "corridor_spline_not_found",
                    format!("{bits} is not a valid entity id"),
                    HINT,
                )
            })?;
            let spline = world.get::<Spline>(ent).cloned().ok_or_else(|| {
                RpcError::new(
                    protocol::NOT_FOUND,
                    "corridor_spline_not_found",
                    format!("entity {bits} has no Spline component"),
                    HINT,
                )
            })?;
            let tf = world
                .get::<GlobalTransform>(ent)
                .map(|gt| gt.0)
                .or_else(|| world.get::<Transform>(ent).map(Transform::compute_affine));
            Ok((spline, tf))
        }
        (None, Some(arr)) => {
            let mut pts = Vec::with_capacity(arr.len());
            for (i, item) in arr.iter().enumerate() {
                let coords = item
                    .as_array()
                    .ok_or_else(|| RpcError::invalid_params(format!("`points[{i}]` must be [x, y, z]")))?;
                if coords.len() != 3 {
                    return Err(RpcError::invalid_params(format!(
                        "`points[{i}]` must have 3 numbers [x, y, z]"
                    )));
                }
                let x = coords[0]
                    .as_f64()
                    .ok_or_else(|| RpcError::invalid_params(format!("`points[{i}][0]` must be a number")))?;
                let y = coords[1]
                    .as_f64()
                    .ok_or_else(|| RpcError::invalid_params(format!("`points[{i}][1]` must be a number")))?;
                let z = coords[2]
                    .as_f64()
                    .ok_or_else(|| RpcError::invalid_params(format!("`points[{i}][2]` must be a number")))?;
                pts.push(Vec3::new(x as f32, y as f32, z as f32));
            }
            let mut spline = Spline::through(pts);
            spline.closed = closed;
            Ok((spline, None))
        }
    }
}

fn profile_from_params(world: &World, params: &Value) -> Result<CorridorProfile, RpcError> {
    let path_str = crate::params::opt_str(params, "profile_path")?;
    let inline_obj = crate::params::opt_object(params, "profile")?;
    if path_str.is_some() && inline_obj.is_some() {
        return Err(RpcError::invalid_params(
            "pass either `profile_path` or `profile`, not both",
        ));
    }
    if let Some(rel) = path_str {
        let full = crate::terrain_heights::project_file(world, rel)?;
        let text =
            crate::req_path::read_text_capped(&full, crate::req_path::MAX_READ_BYTES).map_err(|e| {
                RpcError::new(
                    protocol::INVALID_PARAMS,
                    "corridor_profile_read",
                    format!("could not read `{rel}`: {e}"),
                    HINT,
                )
            })?;
        return CorridorProfile::from_ron(&text).map_err(|e| map_corridor_err(&e));
    }
    if let Some(obj) = inline_obj {
        let mut merged = obj.clone();
        merged
            .entry("format_version")
            .or_insert_with(|| json!(CORRIDOR_FORMAT_VERSION));
        let prof: CorridorProfile = serde_json::from_value(Value::Object(merged)).map_err(|e| {
            RpcError::new(
                protocol::INVALID_PARAMS,
                "corridor_invalid_profile",
                format!("invalid inline corridor profile: {e}"),
                HINT,
            )
        })?;
        prof.validate().map_err(|e| map_corridor_err(&e))?;
        return Ok(prof);
    }
    Ok(CorridorProfile::default())
}

fn clamped_json(clamped: &[ClampedStation]) -> Vec<Value> {
    clamped
        .iter()
        .map(|c| {
            json!({
                "station_m": c.station_m,
                "kind": match c.kind {
                    ClampKind::Cut => "cut",
                    ClampKind::Fill => "fill",
                },
                "max_excess_m": c.max_excess_m,
                "cell_count": c.cell_count,
            })
        })
        .collect()
}

fn bank_kind_name(k: BankKind) -> &'static str {
    match k {
        BankKind::Cut => "cut",
        BankKind::Fill => "fill",
        BankKind::Flush => "flush",
    }
}

fn volumes_summary_json(v: &CorridorVolumes) -> Value {
    let within_bound = (v.cell_cut_m3 - v.aea_cut_m3).abs() <= v.discretization_bound_m3
        && (v.cell_fill_m3 - v.aea_fill_m3).abs() <= v.discretization_bound_m3;
    json!({
        "cell_cut_m3": v.cell_cut_m3,
        "cell_fill_m3": v.cell_fill_m3,
        "cell_net_m3": v.cell_net_m3,
        "aea_cut_m3": v.aea_cut_m3,
        "aea_fill_m3": v.aea_fill_m3,
        "aea_net_m3": v.aea_net_m3,
        "discretization_bound_m3": v.discretization_bound_m3,
        "within_bound": within_bound,
    })
}

fn mask_counts_json(eval: &CorridorEvaluation) -> Value {
    let (cut, fill, bank) = eval.masks.nonzero_counts();
    json!({
        "cut": cut,
        "fill": fill,
        "bank": bank,
    })
}

/// `terrain.corridor_preview`: evaluates a cut-and-fill corridor without modifying the terrain.
pub fn preview(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_agent", "terrain.corridor_preview").entered();
    crate::params::check_known_and_types("terrain.corridor_preview", params, &[])?;
    let entity = crate::terrain_edit_layers::terrain_entity(world, params)?;
    let profile = profile_from_params(world, params)?;
    let source = source_from_params(world, params, profile.clone())?;
    let (eval, branch_count, road_revision_hash) = match source {
        CorridorSourceInput::Spline(spline, tf) => {
            let eval = preview_corridor_in_world(world, entity, &spline, tf.as_ref(), &profile)
                .map_err(|e| map_corridor_err(&e))?;
            (eval, 1usize, None)
        }
        CorridorSourceInput::Road(req) => {
            let root = project_root_of(world);
            let out = preview_road_corridor_in_world(world, entity, root.as_deref(), &req)
                .map_err(|e| map_road_corridor_err(&e))?;
            (
                out.evaluation,
                out.resolved.branches.len(),
                Some(out.resolved.road_revision_hash),
            )
        }
    };
    let p = &eval.preview;
    let stations_summary: Vec<Value> = p
        .stations
        .iter()
        .map(|s| {
            json!({
                "station_m": s.station_m,
                "xz": s.xz,
                "ground_y": s.ground_y,
                "design_y": s.design_y,
                "left_kind": bank_kind_name(s.left_kind),
                "left_catch_offset_m": s.left_catch_offset_m,
                "right_kind": bank_kind_name(s.right_kind),
                "right_catch_offset_m": s.right_catch_offset_m,
            })
        })
        .collect();
    Ok(json!({
        "entity": entity.to_bits(),
        "branch_count": branch_count,
        "road_revision_hash": road_revision_hash,
        "length_m": p.length_m,
        "station_count": p.stations.len(),
        "modified_cells": p.modified_cells,
        "dirty_rect": p.dirty_rect,
        "footprint_bounds_xz": p.footprint_bounds_xz,
        "left_catch_line": p.left_catch_line,
        "right_catch_line": p.right_catch_line,
        "stations": stations_summary,
        "clamped_stations": clamped_json(&p.clamped_stations),
        "junctions": junctions_json(&p.junctions),
        "mask_counts": mask_counts_json(&eval),
        "volumes": volumes_summary_json(&p.volumes),
        "determinism_hash": p.determinism_hash,
    }))
}

/// `terrain.corridor_apply`: applies a cut-and-fill corridor as a non-destructive terrain edit
/// layer and stores cut/fill/bank mask rasters (optionally writing 8-bit PNG masks).
pub fn apply(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_agent", "terrain.corridor_apply").entered();
    crate::params::check_known_and_types("terrain.corridor_apply", params, &[])?;
    let entity = crate::terrain_edit_layers::terrain_entity(world, params)?;
    let profile = profile_from_params(world, params)?;
    let source = source_from_params(world, params, profile.clone())?;
    let layer_name = crate::params::opt_str(params, "layer_name")?
        .unwrap_or("corridor")
        .to_owned();
    let bank_material_layer = match crate::params::opt_u64(params, "bank_material_layer")? {
        None => None,
        Some(v) => Some(
            usize::try_from(v)
                .map_err(|_| RpcError::invalid_params("`bank_material_layer` is out of range"))?,
        ),
    };
    let mask_dir_path = match crate::params::opt_str(params, "mask_dir")? {
        None => None,
        Some(rel) => Some(crate::terrain_heights::project_file(world, rel)?),
    };
    let opts = CorridorApplyOptions {
        layer_name,
        bank_material_layer,
    };
    let (outcome, branch_count, road_revision_hash) = match source {
        CorridorSourceInput::Spline(spline, tf) => {
            let outcome = apply_corridor_to_world(world, entity, &spline, tf.as_ref(), &profile, &opts)
                .map_err(|e| map_corridor_err(&e))?;
            (outcome, 1usize, None)
        }
        CorridorSourceInput::Road(req) => {
            let root = project_root_of(world);
            let out = apply_road_corridor_to_world(world, entity, root.as_deref(), &req, &opts)
                .map_err(|e| map_road_corridor_err(&e))?;
            (
                out.apply,
                out.resolved.branches.len(),
                Some(out.resolved.road_revision_hash),
            )
        }
    };
    let mask_files: Vec<String> = if let Some(dir) = mask_dir_path {
        let safe_prefix: String = outcome
            .layer_name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let written = outcome
            .evaluation
            .masks
            .write_pngs(&dir, &safe_prefix)
            .map_err(|e| map_corridor_err(&e))?;
        written
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect()
    } else {
        Vec::new()
    };
    let p = &outcome.evaluation.preview;
    Ok(json!({
        "entity": entity.to_bits(),
        "branch_count": branch_count,
        "road_revision_hash": road_revision_hash,
        "layer_id": outcome.layer_id,
        "layer_name": outcome.layer_name,
        "recomputed_samples": outcome.recomputed_samples,
        "modified_cells": p.modified_cells,
        "dirty_rect": p.dirty_rect,
        "clamped_stations": clamped_json(&p.clamped_stations),
        "junctions": junctions_json(&p.junctions),
        "mask_counts": mask_counts_json(&outcome.evaluation),
        "mask_files": mask_files,
        "volumes": volumes_summary_json(&p.volumes),
        "determinism_hash": p.determinism_hash,
    }))
}

/// `terrain.corridor_volumes`: returns exact cell-sum volumes, the per-station average-end-area
/// table and mass-haul ordinates, and the derived discretization bound without mutating terrain.
pub fn volumes(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_agent", "terrain.corridor_volumes").entered();
    crate::params::check_known_and_types("terrain.corridor_volumes", params, &[])?;
    let entity = crate::terrain_edit_layers::terrain_entity(world, params)?;
    let profile = profile_from_params(world, params)?;
    let source = source_from_params(world, params, profile.clone())?;
    let (eval, branch_count, road_revision_hash) = match source {
        CorridorSourceInput::Spline(spline, tf) => {
            let eval = preview_corridor_in_world(world, entity, &spline, tf.as_ref(), &profile)
                .map_err(|e| map_corridor_err(&e))?;
            (eval, 1usize, None)
        }
        CorridorSourceInput::Road(req) => {
            let root = project_root_of(world);
            let out = preview_road_corridor_in_world(world, entity, root.as_deref(), &req)
                .map_err(|e| map_road_corridor_err(&e))?;
            (
                out.evaluation,
                out.resolved.branches.len(),
                Some(out.resolved.road_revision_hash),
            )
        }
    };
    let p = &eval.preview;
    let v = &p.volumes;
    let within_bound = (v.cell_cut_m3 - v.aea_cut_m3).abs() <= v.discretization_bound_m3
        && (v.cell_fill_m3 - v.aea_fill_m3).abs() <= v.discretization_bound_m3;
    let table: Vec<Value> = v
        .stations
        .iter()
        .map(|s| {
            json!({
                "station_m": s.station_m,
                "cut_area_m2": s.cut_area_m2,
                "fill_area_m2": s.fill_area_m2,
                "cumulative_cut_m3": s.cumulative_cut_m3,
                "cumulative_fill_m3": s.cumulative_fill_m3,
                "mass_haul_ordinate_m3": s.mass_haul_ordinate_m3,
            })
        })
        .collect();
    Ok(json!({
        "entity": entity.to_bits(),
        "branch_count": branch_count,
        "road_revision_hash": road_revision_hash,
        "length_m": p.length_m,
        "cell_cut_m3": v.cell_cut_m3,
        "cell_fill_m3": v.cell_fill_m3,
        "cell_net_m3": v.cell_net_m3,
        "aea_cut_m3": v.aea_cut_m3,
        "aea_fill_m3": v.aea_fill_m3,
        "aea_net_m3": v.aea_net_m3,
        "discretization_bound_m3": v.discretization_bound_m3,
        "within_bound": within_bound,
        "clamped_stations": clamped_json(&p.clamped_stations),
        "junctions": junctions_json(&p.junctions),
        "stations": table,
        "determinism_hash": p.determinism_hash,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalReply, call_local};
    use regia_terrain::{
        CdlodConfig, Terrain, TerrainCorridorMasks, TerrainEditLayers, TerrainLayers, TerrainMap,
    };

    fn world_with_flat_terrain(root: &std::path::Path, height: f32) -> (World, Entity) {
        let mut world = World::new();
        world.init_resource::<Time>();
        let server = regia_asset::AssetServer::open(regia_asset::AssetServerSettings {
            project_root: root.to_path_buf(),
            platform: "linux".into(),
            content_dir: None,
        })
        .expect("asset server");
        world.insert_resource(server);
        let n = 65u32;
        let map =
            TerrainMap::from_heights(n, n, vec![height; (n * n) as usize], 64.0, 100.0, -50.0).expect("map");
        let hf = map.to_heightfield();
        let terrain = Terrain::new(
            &hf,
            64.0,
            100.0,
            -50.0,
            CdlodConfig::default(),
            4,
            TerrainLayers::default(),
        )
        .expect("terrain");
        let ent = world.spawn(terrain).id();
        (world, ent)
    }

    fn ok_call(world: &mut World, method: &str, params: Value) -> Value {
        match call_local(world, method, params, None) {
            LocalReply::Done(Ok(v)) => v,
            other => panic!("{method} failed: {other:?}"),
        }
    }

    fn err_code(world: &mut World, method: &str, params: Value) -> String {
        match call_local(world, method, params, None) {
            LocalReply::Done(Err(e)) => e
                .data
                .and_then(|d| d.get("code").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_default(),
            other => panic!("expected error from {method}, got {other:?}"),
        }
    }

    #[test]
    fn preview_volumes_and_apply_round_trip_with_masks_and_undo() {
        let dir = regia_test_utils::unique_temp_dir("corridor-agent");
        let (mut world, terrain_ent) = world_with_flat_terrain(&dir, 10.0);

        // Save a .corridor.ron file inside the project root.
        let profile = CorridorProfile {
            bed_half_width_left_m: 4.0,
            bed_half_width_right_m: 4.0,
            cross_fall_pct: 0.0,
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            vertical: regia_terrain::VerticalProfile {
                mode: regia_terrain::VerticalProfileMode::SplineY,
                vertical_curve_k_m: 0.0,
                ..regia_terrain::VerticalProfile::default()
            },
            ..CorridorProfile::default()
        };
        let profile_path = dir.join("roads/cut.corridor.ron");
        std::fs::create_dir_all(profile_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&profile_path, profile.to_ron().expect("ron")).expect("write profile");

        let spline_ent = world
            .spawn((
                regia_terrain::straight_spline([-12.0, 0.0], [12.0, 0.0], 6.0),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();
        let before_bits: Vec<u32> = world
            .get::<Terrain>(terrain_ent)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();

        // 1. Preview leaves terrain untouched bit for bit.
        let prev = ok_call(
            &mut world,
            "terrain.corridor_preview",
            json!({
                "entity": terrain_ent.to_bits(),
                "spline_entity": spline_ent.to_bits(),
                "profile_path": "roads/cut.corridor.ron",
            }),
        );
        assert!(prev["modified_cells"].as_u64().expect("modified") > 0);
        assert!(!prev["left_catch_line"].as_array().expect("left").is_empty());
        assert!(!prev["right_catch_line"].as_array().expect("right").is_empty());
        let after_preview_bits: Vec<u32> = world
            .get::<Terrain>(terrain_ent)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();
        assert_eq!(before_bits, after_preview_bits, "preview must not mutate terrain");

        // 2. Volumes returns exact analytic AEA cut volume (using the quantized TerrainMap height)
        // and agrees within the derived grid discretization bound.
        let g = f64::from(
            world
                .get::<Terrain>(terrain_ent)
                .expect("terrain")
                .map
                .height_at_sample(0, 0),
        );
        let depth = g - 6.0;
        let expected_cut = (8.0 + 1.5 * depth) * depth * 24.0;
        let vols = ok_call(
            &mut world,
            "terrain.corridor_volumes",
            json!({
                "spline_entity": spline_ent.to_bits(),
                "profile_path": "roads/cut.corridor.ron",
            }),
        );
        let aea_cut = vols["aea_cut_m3"].as_f64().expect("aea_cut");
        assert!(
            (aea_cut - expected_cut).abs() < 1.0e-5,
            "aea_cut={aea_cut} expected={expected_cut}"
        );
        assert_eq!(vols["within_bound"], json!(true));
        assert!(!vols["stations"].as_array().expect("stations").is_empty());
        assert_eq!(vols["determinism_hash"], prev["determinism_hash"]);

        // 3. Apply writes edit layer, masks in world, and PNG masks on disk.
        let applied = ok_call(
            &mut world,
            "terrain.corridor_apply",
            json!({
                "spline_entity": spline_ent.to_bits(),
                "profile_path": "roads/cut.corridor.ron",
                "layer_name": "main_road",
                "mask_dir": "out/masks",
            }),
        );
        assert_eq!(applied["layer_name"], json!("main_road"));
        assert_eq!(applied["mask_files"].as_array().expect("mask_files").len(), 3);
        assert!(dir.join("out/masks/main_road_cut.png").exists());
        assert!(dir.join("out/masks/main_road_fill.png").exists());
        assert!(dir.join("out/masks/main_road_bank.png").exists());
        assert!(
            world
                .get::<TerrainEditLayers>(terrain_ent)
                .and_then(|s| s.find("main_road"))
                .is_some()
        );
        assert!(
            world
                .get::<TerrainCorridorMasks>(terrain_ent)
                .and_then(|m| m.layers.get("main_road"))
                .is_some()
        );

        // 4. Deleting the edit layer restores exact terrain height bits.
        let layer_id = applied["layer_id"].as_u64().expect("layer_id");
        let _ = ok_call(
            &mut world,
            "terrain.edit_layer_delete",
            json!({ "layer": layer_id }),
        );
        let restored_bits: Vec<u32> = world
            .get::<Terrain>(terrain_ent)
            .expect("terrain")
            .map
            .heights()
            .iter()
            .map(|h| h.to_bits())
            .collect();
        assert_eq!(before_bits, restored_bits);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corridor_error_codes_and_path_confinement() {
        let dir = regia_test_utils::unique_temp_dir("corridor-agent-err");
        let (mut world, _) = world_with_flat_terrain(&dir, 10.0);

        assert_eq!(
            err_code(
                &mut world,
                "terrain.corridor_preview",
                json!({ "spline_entity": 999999 }),
            ),
            "corridor_spline_not_found"
        );
        assert_eq!(
            err_code(
                &mut world,
                "terrain.corridor_preview",
                json!({ "points": [[0.0, 0.0, 0.0]] }),
            ),
            "corridor_invalid_spline"
        );
        assert_eq!(
            err_code(
                &mut world,
                "terrain.corridor_preview",
                json!({
                    "points": [[-5.0, 0.0, 0.0], [5.0, 0.0, 0.0]],
                    "profile": { "cut_slope_hv": -1.0 },
                }),
            ),
            "corridor_invalid_profile"
        );
        // Path traversal refused on mask_dir and profile_path.
        assert!(matches!(
            call_local(
                &mut world,
                "terrain.corridor_apply",
                json!({
                    "points": [[-5.0, 6.0, 0.0], [5.0, 6.0, 0.0]],
                    "mask_dir": "../escape",
                }),
                None,
            ),
            LocalReply::Done(Err(_))
        ));
        // Missing road asset returns corridor_road_not_found, never panics.
        assert_eq!(
            err_code(
                &mut world,
                "terrain.corridor_preview",
                json!({ "road_asset": "roads/missing.road.ron" }),
            ),
            "corridor_road_not_found"
        );
        assert_eq!(
            err_code(
                &mut world,
                "terrain.corridor_preview",
                json!({ "road_asset": "../outside.road.ron" }),
            ),
            "corridor_road_invalid_path"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn road_linked_corridor_preview_apply_edit_and_junction_via_agent() {
        let dir = regia_test_utils::unique_temp_dir("corridor-agent-road");
        let (mut world, _terrain_ent) = world_with_flat_terrain(&dir, 10.0);

        let road_path = dir.join("roads/main.road.ron");
        std::fs::create_dir_all(road_path.parent().expect("parent")).expect("mkdir");
        std::fs::write(
            &road_path,
            "RoadProfile(format_version: 1, width_m: 6.0, shoulders_m: (1.0, 1.0), cross_slope_pct: 0.0, junction: (margin_m: 1.0, material: None))\n",
        )
        .expect("write road");

        let e_a = world
            .spawn((
                regia_scene::components::Name::new("RoadA"),
                regia_terrain::straight_spline([-20.0, 0.0], [20.0, 0.0], 6.5),
                regia_procgen::road::RoadOf::new("roads/main.road.ron"),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();
        let e_b = world
            .spawn((
                regia_scene::components::Name::new("RoadB"),
                regia_terrain::straight_spline([0.0, -20.0], [0.0, 20.0], 7.5),
                regia_procgen::road::RoadOf::new("roads/main.road.ron"),
                Transform::IDENTITY,
                GlobalTransform::IDENTITY,
            ))
            .id();

        // Save a .corridor.ron profile referencing roads/main.road.ron via source_road.
        let prof = CorridorProfile {
            cut_slope_hv: 1.5,
            fill_slope_hv: 2.0,
            vertical: regia_terrain::VerticalProfile {
                mode: regia_terrain::VerticalProfileMode::SplineY,
                max_grade_pct: 10.0,
                vertical_curve_k_m: 0.0,
                ..regia_terrain::VerticalProfile::default()
            },
            source_road: Some(regia_terrain::CorridorRoadSource {
                road_asset: "roads/main.road.ron".to_owned(),
                ..regia_terrain::CorridorRoadSource::default()
            }),
            ..CorridorProfile::default()
        };
        std::fs::write(dir.join("roads/linked.corridor.ron"), prof.to_ron().expect("ron")).expect("write");

        // Preview via profile_path alone resolves both RoadOf splines and blends the junction.
        let prev1 = ok_call(
            &mut world,
            "terrain.corridor_preview",
            json!({ "profile_path": "roads/linked.corridor.ron" }),
        );
        let prev2 = ok_call(
            &mut world,
            "terrain.corridor_preview",
            json!({ "profile_path": "roads/linked.corridor.ron" }),
        );
        assert_eq!(prev1["branch_count"], json!(2));
        assert_eq!(prev1["determinism_hash"], prev2["determinism_hash"]);
        assert_eq!(prev1["road_revision_hash"], prev2["road_revision_hash"]);
        let junctions = prev1["junctions"].as_array().expect("junctions");
        assert_eq!(junctions.len(), 1);
        assert!(junctions[0]["max_bed_step_m"].as_f64().expect("bed_step") <= 0.02);
        assert!(junctions[0]["max_excess_step_m"].as_f64().expect("excess_step") <= 0.05);

        // Editing RoadA's spline moves the corridor and changes both hashes.
        *world.get_mut::<Spline>(e_a).expect("spline") =
            regia_terrain::straight_spline([-20.0, 4.0], [20.0, 4.0], 6.5);
        let moved = ok_call(
            &mut world,
            "terrain.corridor_preview",
            json!({ "profile_path": "roads/linked.corridor.ron" }),
        );
        assert_ne!(prev1["determinism_hash"], moved["determinism_hash"]);
        assert_ne!(prev1["road_revision_hash"], moved["road_revision_hash"]);

        // Apply via explicit road_entities works and reports junction diagnostics.
        let applied = ok_call(
            &mut world,
            "terrain.corridor_apply",
            json!({
                "road_entities": [e_a.to_bits(), e_b.to_bits()],
                "profile": {
                    "vertical": { "mode": "SplineY", "max_grade_pct": 10.0, "vertical_curve_k_m": 0.0 }
                },
                "layer_name": "linked_junction",
            }),
        );
        assert_eq!(applied["branch_count"], json!(2));
        assert_eq!(applied["junctions"].as_array().expect("junctions").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A pipe under the project root has no writer: opening it would never return.
    #[cfg(unix)]
    #[test]
    fn a_pipe_for_a_profile_is_refused() {
        let code = crate::req_path::pipes::answers(|| {
            let dir = regia_test_utils::unique_temp_dir("corridor-pipe");
            crate::req_path::pipes::pipe(&dir.join("pipe.corridor.ron"));
            let (mut world, _) = world_with_flat_terrain(&dir, 0.0);
            err_code(
                &mut world,
                "terrain.corridor_preview",
                json!({
                    "points": [[-5.0, 6.0, 0.0], [5.0, 6.0, 0.0]],
                    "profile_path": "pipe.corridor.ron",
                }),
            )
        });
        assert_eq!(code.as_deref(), Some("corridor_profile_read"));
    }
}
