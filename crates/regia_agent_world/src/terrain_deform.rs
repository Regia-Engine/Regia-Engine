// SPDX-License-Identifier: MPL-2.0
//! Transactional runtime terrain deformation on the agent protocol (ADR-16495,
//! `book/agents/terrain-deform.md`):
//! - `terrain.deform_begin`: open a deformation transaction confined to a region.
//! - `terrain.deform_submit`: queue a deterministic fixed-point brush op (`dig`, `add`,
//!   `set_height`, `smooth`, `crater`) into the open transaction.
//! - `terrain.deform_commit`: atomically apply queued ops, report removed/added volume (`m^3`) and
//!   cave-clamped sample count, update render height tiles, physics collider chunks, nav, scatter,
//!   and water shore.
//! - `terrain.deform_restore`: roll back terrain heights and journal to a prior sequence point.
//! - `terrain.deform_state`: read open transaction id, queued op count, journal length, last
//!   commit volume, cumulative volume, cave boundary summary, and canonical state digest.
//! - `terrain.deform_save`: atomically save the ordered journal (`RGTD` v1) or a compacted
//!   override snapshot (`RGTS` v1) under the project root.
//! - `terrain.deform_load`: replay a saved journal or apply a compacted snapshot onto the first
//!   `Terrain` (late-join / save restore).

use regia_app::prelude::*;
use regia_framework::terrain_collider::flush_terrain_collider_rect;
use regia_terrain::water_body::plugin::flush_terrain_shore;
use regia_terrain::{
    DEFORM_JOURNAL_MAGIC, DEFORM_SNAPSHOT_MAGIC, DeformJournal, DeformOp, DeformOpMm, DeformRegion,
    DeformSnapshot, DeformTxError, DeformTxId, DirtyRect, FalloffProfile, MAX_DEFORM_BLOB_BYTES, Terrain,
    TerrainDeformation, VolumeAccounting, apply_deformation_journal, apply_deformation_snapshot,
    commit_terrain_deformation, restore_terrain_deformation,
};
use serde_json::{Map, Value, json};

use crate::params::{check_known_and_types, opt_array, opt_bool, opt_f64, opt_object, opt_str, opt_u64};
use crate::protocol::{self, RpcError};
use crate::terrain_runtime::{first_terrain, no_terrain};

const HINT: &str = "see book/agents/terrain-deform.md";

fn coded(code: i64, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, reason, message, HINT)
}

fn deform_error(e: &DeformTxError) -> RpcError {
    let code = match e {
        DeformTxError::TooManyOps | DeformTxError::JournalFull => protocol::RATE_LIMITED,
        _ => protocol::INVALID_PARAMS,
    };
    coded(code, e.code(), e.to_string())
}

fn ensure_deform_resource(world: &mut World) {
    if !world.contains_resource::<TerrainDeformation>() {
        world.insert_resource(TerrainDeformation::new());
    }
}

fn read_vec2(arr: &[Value], field: &str, reason: &str) -> Result<[f32; 2], RpcError> {
    if arr.len() != 2 {
        return Err(coded(
            protocol::INVALID_PARAMS,
            reason,
            format!("`{field}` must have exactly 2 finite numbers"),
        ));
    }
    let mut out = [0.0f32; 2];
    for (slot, item) in out.iter_mut().zip(arr.iter()) {
        let Some(v) = item.as_f64() else {
            return Err(coded(
                protocol::INVALID_PARAMS,
                reason,
                format!("`{field}` elements must be numbers"),
            ));
        };
        let f = v as f32;
        if !f.is_finite() {
            return Err(coded(
                protocol::INVALID_PARAMS,
                reason,
                format!("`{field}` elements must be finite"),
            ));
        }
        *slot = f;
    }
    Ok(out)
}

fn parse_region(obj: Option<&Map<String, Value>>) -> Result<DeformRegion, RpcError> {
    let Some(map) = obj else {
        return Ok(DeformRegion::Full);
    };
    let kind = match map.get("kind") {
        None | Some(Value::Null) => "full",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(coded(
                protocol::INVALID_PARAMS,
                "deform_bad_region",
                "`region.kind` must be a string",
            ));
        }
    };
    match kind {
        "full" => Ok(DeformRegion::Full),
        "box" => {
            let min_arr = map.get("min").and_then(Value::as_array).ok_or_else(|| {
                coded(
                    protocol::INVALID_PARAMS,
                    "deform_bad_region",
                    "`region.min` ([x, z]) is required for kind=\"box\"",
                )
            })?;
            let max_arr = map.get("max").and_then(Value::as_array).ok_or_else(|| {
                coded(
                    protocol::INVALID_PARAMS,
                    "deform_bad_region",
                    "`region.max` ([x, z]) is required for kind=\"box\"",
                )
            })?;
            let min = read_vec2(min_arr, "region.min", "deform_bad_region")?;
            let max = read_vec2(max_arr, "region.max", "deform_bad_region")?;
            Ok(DeformRegion::WorldBox { min, max })
        }
        "circle" => {
            let center_arr = map.get("center").and_then(Value::as_array).ok_or_else(|| {
                coded(
                    protocol::INVALID_PARAMS,
                    "deform_bad_region",
                    "`region.center` ([x, z]) is required for kind=\"circle\"",
                )
            })?;
            let center = read_vec2(center_arr, "region.center", "deform_bad_region")?;
            let radius_m = map.get("radius_m").and_then(Value::as_f64).ok_or_else(|| {
                coded(
                    protocol::INVALID_PARAMS,
                    "deform_bad_region",
                    "`region.radius_m` is required for kind=\"circle\"",
                )
            })? as f32;
            Ok(DeformRegion::Circle { center, radius_m })
        }
        other => Err(coded(
            protocol::INVALID_PARAMS,
            "deform_bad_region",
            format!("unknown region kind `{other}`; expected full, box, or circle"),
        )),
    }
}

fn parse_falloff(name: Option<&str>) -> Result<FalloffProfile, RpcError> {
    match name.unwrap_or("smoothstep") {
        "flat" => Ok(FalloffProfile::Flat),
        "linear" => Ok(FalloffProfile::Linear),
        "smoothstep" => Ok(FalloffProfile::Smoothstep),
        "quadratic" => Ok(FalloffProfile::Quadratic),
        "cosine" => Ok(FalloffProfile::Cosine),
        other => Err(RpcError::invalid_params(format!(
            "unknown `falloff` `{other}`; expected flat, linear, smoothstep, quadratic, or cosine"
        ))),
    }
}

fn volume_json(v: VolumeAccounting) -> Value {
    json!({
        "removed_m3": v.removed_m3,
        "added_m3": v.added_m3,
        "net_m3": v.net_m3,
        "removed_mm3": v.removed_mm3.to_string(),
        "added_mm3": v.added_mm3.to_string(),
    })
}

fn rect_json(r: DirtyRect) -> Value {
    json!({
        "col_start": r.col_start,
        "col_end": r.col_end,
        "row_start": r.row_start,
        "row_end": r.row_end,
    })
}

fn region_json(r: DeformRegion) -> Value {
    match r {
        DeformRegion::Full => json!({ "kind": "full" }),
        DeformRegion::WorldBox { min, max } => json!({ "kind": "box", "min": min, "max": max }),
        DeformRegion::Circle { center, radius_m } => {
            json!({ "kind": "circle", "center": center, "radius_m": radius_m })
        }
    }
}

/// `terrain.deform_begin`: open a deformation transaction on a region.
pub fn deform_begin(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.deform_begin", params, &[])?;
    let region = parse_region(opt_object(params, "region")?)?;
    if first_terrain(world).is_none() {
        return Err(no_terrain());
    }
    ensure_deform_resource(world);
    let mut deform = world.resource_mut::<TerrainDeformation>();
    let tx = deform.begin(region).map_err(|e| deform_error(&e))?;
    Ok(json!({
        "tx_id": tx.0,
        "journal_len": deform.journal_len(),
        "journal_seq": deform.journal_seq(),
        "region": region_json(region),
    }))
}

/// `terrain.deform_submit`: queue an edit op into the open transaction.
pub fn deform_submit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.deform_submit", params, &[])?;
    let op_kind = opt_str(params, "op")?.ok_or_else(|| {
        RpcError::invalid_params("`op` (dig, add, set_height, smooth, or crater) is required")
    })?;
    let center_arr = opt_array(params, "center")?.ok_or_else(|| {
        coded(
            protocol::INVALID_PARAMS,
            "deform_bad_center",
            "`center` ([x, z]) is required",
        )
    })?;
    let center = read_vec2(center_arr, "center", "deform_bad_center")?;
    let radius_m = opt_f64(params, "radius_m")?.ok_or_else(|| {
        coded(
            protocol::INVALID_PARAMS,
            "deform_bad_radius",
            "`radius_m` (> 0) is required",
        )
    })? as f32;
    let falloff = parse_falloff(opt_str(params, "falloff")?)?;

    let op = match op_kind {
        "dig" => {
            let depth_m = opt_f64(params, "depth_m")?.ok_or_else(|| {
                coded(
                    protocol::INVALID_PARAMS,
                    "deform_bad_depth",
                    "`depth_m` is required for op=\"dig\"",
                )
            })? as f32;
            DeformOp::Dig {
                center,
                radius_m,
                depth_m,
                falloff,
            }
        }
        "add" => {
            let height_m = opt_f64(params, "height_m")?.ok_or_else(|| {
                coded(
                    protocol::INVALID_PARAMS,
                    "deform_bad_depth",
                    "`height_m` is required for op=\"add\"",
                )
            })? as f32;
            DeformOp::Add {
                center,
                radius_m,
                height_m,
                falloff,
            }
        }
        "set_height" => {
            let target_height_m = opt_f64(params, "target_height_m")?.ok_or_else(|| {
                coded(
                    protocol::INVALID_PARAMS,
                    "deform_bad_depth",
                    "`target_height_m` is required for op=\"set_height\"",
                )
            })? as f32;
            let strength = opt_f64(params, "strength")?.unwrap_or(1.0) as f32;
            DeformOp::SetHeight {
                center,
                radius_m,
                target_height_m,
                strength,
                falloff,
            }
        }
        "smooth" => {
            let strength = opt_f64(params, "strength")?.unwrap_or(0.5) as f32;
            let iterations = opt_u64(params, "iterations")?
                .unwrap_or(1)
                .min(u64::from(u32::MAX)) as u32;
            DeformOp::Smooth {
                center,
                radius_m,
                strength,
                iterations,
                falloff,
            }
        }
        "crater" => {
            let depth_m = opt_f64(params, "depth_m")?.ok_or_else(|| {
                coded(
                    protocol::INVALID_PARAMS,
                    "deform_bad_depth",
                    "`depth_m` is required for op=\"crater\"",
                )
            })? as f32;
            let rim_height_m = opt_f64(params, "rim_height_m")?.unwrap_or(0.0) as f32;
            DeformOp::Crater {
                center,
                radius_m,
                depth_m,
                rim_height_m,
                falloff,
            }
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown `op` `{other}`; expected dig, add, set_height, smooth, or crater"
            )));
        }
    };

    ensure_deform_resource(world);
    let tx_id = match opt_u64(params, "tx_id")? {
        Some(id) => DeformTxId(id),
        None => world
            .resource::<TerrainDeformation>()
            .open_tx()
            .ok_or_else(|| deform_error(&DeformTxError::NoOpenTransaction))?,
    };
    let queued_ops = world
        .resource_mut::<TerrainDeformation>()
        .submit(tx_id, op)
        .map_err(|e| deform_error(&e))?;
    Ok(json!({
        "tx_id": tx_id.0,
        "queued_ops": queued_ops,
    }))
}

/// `terrain.deform_commit`: atomically apply the open transaction to the first `Terrain`.
pub fn deform_commit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.deform_commit", params, &[])?;
    let flush_collider = opt_bool(params, "flush_collider")?.unwrap_or(true);
    let flush_shore = opt_bool(params, "flush_shore")?.unwrap_or(false);
    if first_terrain(world).is_none() {
        return Err(no_terrain());
    }
    ensure_deform_resource(world);
    let tx_id = match opt_u64(params, "tx_id")? {
        Some(id) => DeformTxId(id),
        None => world
            .resource::<TerrainDeformation>()
            .open_tx()
            .ok_or_else(|| deform_error(&DeformTxError::NoOpenTransaction))?,
    };
    let commit = commit_terrain_deformation(world, tx_id).map_err(|e| deform_error(&e))?;
    let chunks_rebuilt = if flush_collider && !commit.dirty_rect.is_empty() {
        flush_terrain_collider_rect(world, &commit.dirty_rect)
    } else {
        0
    };
    if flush_shore && !commit.dirty_rect.is_empty() {
        let _ = flush_terrain_shore(world);
    }
    let journal_len = world.resource::<TerrainDeformation>().journal_len();
    Ok(json!({
        "tx_id": commit.tx_id.0,
        "seq": commit.seq,
        "journal_len": journal_len,
        "samples_changed": commit.samples_changed,
        "cave_clamped_samples": commit.cave_clamped_samples,
        "dirty_rect": rect_json(commit.dirty_rect),
        "volume": volume_json(commit.volume),
        "chunks_rebuilt": chunks_rebuilt,
        "digest": format!("{:016x}", commit.digest),
    }))
}

/// `terrain.deform_restore`: roll back terrain heights and journal to sequence `point`.
pub fn deform_restore(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.deform_restore", params, &[])?;
    let point = opt_u64(params, "point")?.ok_or_else(|| {
        coded(
            protocol::INVALID_PARAMS,
            "deform_bad_restore_point",
            "`point` (journal sequence >= 0) is required",
        )
    })?;
    let flush_collider = opt_bool(params, "flush_collider")?.unwrap_or(true);
    let flush_shore = opt_bool(params, "flush_shore")?.unwrap_or(false);
    if first_terrain(world).is_none() {
        return Err(no_terrain());
    }
    ensure_deform_resource(world);
    let restore = restore_terrain_deformation(world, point).map_err(|e| deform_error(&e))?;
    let chunks_rebuilt = if flush_collider && !restore.dirty_rect.is_empty() {
        flush_terrain_collider_rect(world, &restore.dirty_rect)
    } else {
        0
    };
    if flush_shore && !restore.dirty_rect.is_empty() {
        let _ = flush_terrain_shore(world);
    }
    let journal_len = world.resource::<TerrainDeformation>().journal_len();
    Ok(json!({
        "point": restore.point,
        "journal_len": journal_len,
        "entries_rolled_back": restore.entries_rolled_back,
        "samples_changed": restore.samples_changed,
        "dirty_rect": rect_json(restore.dirty_rect),
        "remaining_volume": volume_json(restore.remaining_volume),
        "chunks_rebuilt": chunks_rebuilt,
        "digest": format!("{:016x}", restore.digest),
    }))
}

/// Most imprint operations `terrain.deform_state` lists in `recent_imprints`.
const MAX_RECENT_IMPRINTS: usize = 8;

/// Count of body imprint operations in the journal and the newest of them, newest first.
fn imprint_ops_json(deform: &TerrainDeformation) -> (u64, Vec<Value>) {
    let m = |mm: i32| f64::from(mm) / 1000.0;
    let mut count = 0u64;
    let mut recent = Vec::new();
    for entry in deform.journal().iter().rev() {
        for op in entry.ops.iter().rev() {
            let DeformOpMm::Imprint {
                center_mm,
                half_extents_mm,
                disc,
                floor_mm,
                max_cut_mm,
                rim_width_mm,
                ..
            } = *op
            else {
                continue;
            };
            count += 1;
            if recent.len() < MAX_RECENT_IMPRINTS {
                recent.push(json!({
                    "seq": entry.seq,
                    "footprint": if disc { "disc" } else { "box" },
                    "center_m": [m(center_mm[0]), m(center_mm[1])],
                    "half_extents_m": [m(half_extents_mm[0]), m(half_extents_mm[1])],
                    "floor_height_m": m(floor_mm),
                    "max_cut_m": m(max_cut_mm),
                    "rim_width_m": m(rim_width_mm),
                }));
            }
        }
    }
    (count, recent)
}

/// `terrain.deform_state`: read-only inspection of transaction state, journal length, last commit
/// volume, cumulative volume, cave boundaries, and digest.
pub fn deform_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.deform_state", params, &[])?;
    let has_terrain = first_terrain(world).is_some();
    let Some(deform) = world.get_resource::<TerrainDeformation>() else {
        return Ok(json!({
            "has_terrain": has_terrain,
            "open_tx": Value::Null,
            "queued_ops": 0,
            "journal_len": 0,
            "journal_seq": 0,
            "baseline_seq": 0,
            "override_count": 0,
            "last_commit_volume": Value::Null,
            "total_volume": volume_json(VolumeAccounting::default()),
            "cave_boundaries": {
                "roofs": 0,
                "volumes": 0,
                "entrances": 0,
                "ring_pins": 0,
                "cut_cells": 0,
                "min_cover_mm": 0,
            },
            "digest": format!("{:016x}", TerrainDeformation::default().state_digest()),
            "imprint_ops": 0,
            "recent_imprints": [],
        }));
    };
    let cb = match deform.cave_boundary() {
        Some(c) => json!({
            "roofs": c.roofs.len(),
            "volumes": c.volumes.len(),
            "entrances": c.entrances.len(),
            "ring_pins": c.ring_pins.len(),
            "cut_cells": c.cut_cells.len(),
            "min_cover_mm": c.min_cover_mm,
        }),
        None => json!({
            "roofs": 0,
            "volumes": 0,
            "entrances": 0,
            "ring_pins": 0,
            "cut_cells": 0,
            "min_cover_mm": 0,
        }),
    };
    let (imprint_ops, recent_imprints) = imprint_ops_json(deform);
    Ok(json!({
        "has_terrain": has_terrain,
        "open_tx": deform.open_tx().map(|id| id.0),
        "queued_ops": deform.queued_ops(),
        "journal_len": deform.journal_len(),
        "journal_seq": deform.journal_seq(),
        "baseline_seq": deform.baseline_seq(),
        "override_count": deform.override_count(),
        "last_commit_volume": deform.last_commit_volume().map(volume_json),
        "total_volume": volume_json(deform.total_volume()),
        "cave_boundaries": cb,
        "digest": format!("{:016x}", deform.state_digest()),
        "imprint_ops": imprint_ops,
        "recent_imprints": recent_imprints,
    }))
}

/// `terrain.deform_save`: atomically save the deformation journal (`RGTD` v1) or compacted
/// override snapshot (`RGTS` v1) under the project root.
pub fn deform_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.deform_save", params, &[])?;
    let path = opt_str(params, "path")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`path` (relative to the project root) is required"))?;
    let mode = opt_str(params, "mode")?.unwrap_or("journal");
    if mode != "journal" && mode != "snapshot" {
        return Err(RpcError::invalid_params(format!(
            "unknown `mode` `{mode}`; expected journal or snapshot"
        )));
    }
    let file = crate::req_path::project_path(world, "path", path)?;
    let entity = first_terrain(world).ok_or_else(no_terrain)?;
    ensure_deform_resource(world);

    let (bytes, journal_len, journal_seq, override_count, digest) = {
        let terrain = world.get::<Terrain>(entity).ok_or_else(no_terrain)?;
        let deform = world.resource::<TerrainDeformation>();
        let bytes = if mode == "snapshot" {
            deform
                .export_snapshot(&terrain.map)
                .to_bytes()
                .map_err(|e| deform_error(&e))?
        } else {
            deform
                .export_journal(&terrain.map)
                .to_bytes()
                .map_err(|e| deform_error(&e))?
        };
        (
            bytes,
            deform.journal_len(),
            deform.journal_seq(),
            deform.override_count(),
            deform.state_digest(),
        )
    };

    crate::bake_export::write_atomic(&file, &bytes).map_err(|e| {
        coded(
            protocol::INTERNAL_ERROR,
            "deform_io_write",
            format!("{path}: {e}"),
        )
    })?;

    Ok(json!({
        "path": path,
        "mode": mode,
        "bytes": bytes.len(),
        "journal_len": journal_len,
        "journal_seq": journal_seq,
        "override_count": override_count,
        "digest": format!("{digest:016x}"),
    }))
}

/// `terrain.deform_load`: load and apply a saved `RGTD` journal or `RGTS` compacted snapshot
/// under the project root onto the first `Terrain` (late-join / save restore).
pub fn deform_load(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.deform_load", params, &[])?;
    let path = opt_str(params, "path")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`path` (relative to the project root) is required"))?;
    let flush_collider = opt_bool(params, "flush_collider")?.unwrap_or(true);
    let flush_shore = opt_bool(params, "flush_shore")?.unwrap_or(false);
    let file = crate::req_path::project_path(world, "path", path)?;

    let meta = std::fs::metadata(&file)
        .map_err(|e| coded(protocol::NOT_FOUND, "deform_io_read", format!("{path}: {e}")))?;
    if meta.len() > MAX_DEFORM_BLOB_BYTES as u64 {
        return Err(coded(
            protocol::INVALID_PARAMS,
            "deform_blob_decode",
            format!(
                "{path}: {} bytes exceeds limit ({MAX_DEFORM_BLOB_BYTES})",
                meta.len()
            ),
        ));
    }
    let bytes = crate::req_path::read_file_capped(&file, MAX_DEFORM_BLOB_BYTES as u64)
        .map_err(|e| coded(protocol::NOT_FOUND, "deform_io_read", format!("{path}: {e}")))?;
    if bytes.len() < 4 {
        return Err(coded(
            protocol::INVALID_PARAMS,
            "deform_blob_decode",
            format!("{path}: file is truncated"),
        ));
    }

    if first_terrain(world).is_none() {
        return Err(no_terrain());
    }
    ensure_deform_resource(world);

    let (mode, report) = if &bytes[0..4] == DEFORM_JOURNAL_MAGIC {
        let journal = DeformJournal::from_bytes(&bytes).map_err(|e| deform_error(&e))?;
        let rep = apply_deformation_journal(world, &journal).map_err(|e| deform_error(&e))?;
        ("journal", rep)
    } else if &bytes[0..4] == DEFORM_SNAPSHOT_MAGIC {
        let snap = DeformSnapshot::from_bytes(&bytes).map_err(|e| deform_error(&e))?;
        let rep = apply_deformation_snapshot(world, &snap).map_err(|e| deform_error(&e))?;
        ("snapshot", rep)
    } else {
        return Err(coded(
            protocol::INVALID_PARAMS,
            "deform_blob_decode",
            format!("{path}: unrecognized magic header (expected RGTD or RGTS)"),
        ));
    };

    let chunks_rebuilt = if flush_collider && !report.dirty_rect.is_empty() {
        flush_terrain_collider_rect(world, &report.dirty_rect)
    } else {
        0
    };
    if flush_shore && !report.dirty_rect.is_empty() {
        let _ = flush_terrain_shore(world);
    }

    Ok(json!({
        "path": path,
        "mode": mode,
        "bytes": bytes.len(),
        "seq": report.seq,
        "journal_len": world.resource::<TerrainDeformation>().journal_len(),
        "entries_replayed": report.entries_replayed,
        "samples_written": report.samples_written,
        "dirty_rect": rect_json(report.dirty_rect),
        "total_volume": volume_json(report.total_volume),
        "chunks_rebuilt": chunks_rebuilt,
        "digest": format!("{:016x}", report.digest),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_terrain::{CdlodConfig, TerrainHeightsChanged, TerrainLayers};

    fn world_with_terrain() -> World {
        let mut world = World::new();
        world.init_resource::<Messages<TerrainHeightsChanged>>();
        world.init_resource::<TerrainDeformation>();
        let hf = regia_asset::Heightfield {
            width: 33,
            height: 33,
            samples: vec![32768; 33 * 33],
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
        world.spawn(terrain);
        world
    }

    #[test]
    fn begin_submit_commit_state_and_restore_round_trip() {
        let mut world = world_with_terrain();
        let begin = deform_begin(&mut world, &json!({})).expect("begin");
        let tx_id = begin["tx_id"].as_u64().expect("tx_id");

        let sub = deform_submit(
            &mut world,
            &json!({
                "tx_id": tx_id,
                "op": "dig",
                "center": [0.0, 0.0],
                "radius_m": 6.0,
                "depth_m": 2.0,
                "falloff": "quadratic"
            }),
        )
        .expect("submit");
        assert_eq!(sub["queued_ops"], 1);

        let commit = deform_commit(&mut world, &json!({ "tx_id": tx_id })).expect("commit");
        assert_eq!(commit["seq"], 1);
        assert_eq!(commit["journal_len"], 1);
        assert!(commit["volume"]["removed_m3"].as_f64().expect("vol") > 10.0);

        let state = deform_state(&mut world, &json!({})).expect("state");
        assert_eq!(state["journal_len"], 1);
        assert!(state["last_commit_volume"]["removed_m3"].as_f64().expect("vol") > 10.0);

        let rest = deform_restore(&mut world, &json!({ "point": 0 })).expect("restore");
        assert_eq!(rest["point"], 0);
        assert_eq!(rest["journal_len"], 0);
    }

    /// A pipe under the project root has no writer: opening it would never return.
    #[cfg(unix)]
    #[test]
    fn a_pipe_for_a_deform_blob_is_refused() {
        let code = crate::req_path::pipes::answers(|| {
            let root = regia_test_utils::unique_temp_dir("agent_terrain_deform_pipe");
            let mut world = world_with_terrain();
            world.insert_resource(crate::AgentSettings {
                project_dir: Some(root.clone()),
            });
            crate::req_path::pipes::pipe(&root.join("pipe.bin"));
            let error = deform_load(&mut world, &json!({ "path": "pipe.bin" })).expect_err("a pipe");
            error.data.expect("data")["code"].clone()
        });
        assert_eq!(code, Some(json!("deform_io_read")));
    }
}
