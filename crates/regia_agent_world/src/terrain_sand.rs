// SPDX-License-Identifier: MPL-2.0
//! Sand slump on the agent protocol (ADR-16530, `book/agents/terrain-sand.md`).
//!
//! The schema allows one dot, so the methods are `terrain.sand_config`, `terrain.sand_relax`,
//! `terrain.sand_state`, and `terrain.sand_wetness` rather than `terrain.sand.*`.

use regia_app::prelude::*;
use regia_framework::terrain_collider::flush_terrain_collider_rect;
use regia_terrain::water_body::plugin::flush_terrain_shore;
use regia_terrain::{
    DeformCommit, DeformOp, DeformRegion, DeformTxError, DeformTxId, GpuSandSlumpHandle, SandMaterial,
    SandMaterialAngles, SandMaterialTable, SandParamError, SandSlumpBudget, SandSlumpRuntime,
    SandSlumpSettings, SandSlumpSolverKind, SandWetnessMask, Terrain, TerrainDeformation, VolumeAccounting,
    angle_deg_to_tan, commit_terrain_deformation, moisture_to_milli,
};
use serde_json::{Value, json};

use crate::params::{check_known_and_types, opt_array, opt_bool, opt_f64, opt_object, opt_u64};
use crate::protocol::{self, RpcError};
use crate::terrain_runtime::{first_terrain, no_terrain};

const HINT: &str = "see book/agents/terrain-sand.md";

fn coded(code: i64, reason: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(code, reason, message, HINT)
}

fn sand_tx_error(err: &DeformTxError) -> RpcError {
    let (rpc, reason) = match err {
        DeformTxError::JournalFull => (protocol::RATE_LIMITED, err.code()),
        DeformTxError::BadRegion(_) | DeformTxError::BadCenter(_) | DeformTxError::BadRadius(_) => {
            (protocol::INVALID_PARAMS, "sand_bad_region")
        }
        other => (protocol::INVALID_PARAMS, other.code()),
    };
    coded(rpc, reason, err.to_string())
}

fn wetness_err(message: impl Into<String>) -> RpcError {
    coded(protocol::INVALID_PARAMS, "sand_bad_wetness", message)
}

fn sand_param_err(err: &SandParamError) -> RpcError {
    coded(protocol::INVALID_PARAMS, err.code(), err.to_string())
}

fn material_err(message: impl Into<String>) -> RpcError {
    coded(protocol::INVALID_PARAMS, "sand_bad_material", message)
}

fn current_materials(world: &World) -> SandMaterialTable {
    if let Some(table) = world.get_resource::<SandMaterialTable>() {
        return table.clone();
    }
    world
        .get_resource::<TerrainDeformation>()
        .map(|deform| deform.material_table().clone())
        .unwrap_or_default()
}

fn materials_json(table: &SandMaterialTable, settings: &SandSlumpSettings) -> Value {
    let mut map = serde_json::Map::new();
    for mat in SandMaterial::ALL {
        let resolved = table.resolve_material_angles(mat, settings);
        let is_override = table.material(mat).is_some();
        map.insert(
            mat.id().to_owned(),
            json!({
                "dry_repose_tan": resolved.dry_repose_tan,
                "wet_repose_tan": resolved.wet_repose_tan,
                "soaked_repose_tan": resolved.soaked_repose_tan,
                "wet_at": resolved.wet_at,
                "soaked_at": resolved.soaked_at,
                "override": is_override,
            }),
        );
    }
    Value::Object(map)
}

fn parse_material_angles(
    entry: &Value,
    base: SandMaterialAngles,
) -> Result<Option<SandMaterialAngles>, RpcError> {
    if entry.is_null() {
        return Ok(None);
    }
    let Some(obj) = entry.as_object() else {
        return Err(material_err(
            "each entry in `materials` must be an object or null",
        ));
    };
    let mut angles = base;
    for (key, value) in obj {
        let Some(num) = value.as_f64() else {
            return Err(material_err(format!(
                "material field `{key}` must be a finite number"
            )));
        };
        let v = num as f32;
        match key.as_str() {
            "dry_repose_tan" => angles.dry_repose_tan = v,
            "wet_repose_tan" => angles.wet_repose_tan = v,
            "soaked_repose_tan" => angles.soaked_repose_tan = v,
            "dry_angle_deg" => {
                angles.dry_repose_tan = angle_deg_to_tan(v).map_err(|err| sand_param_err(&err))?;
            }
            "wet_angle_deg" => {
                angles.wet_repose_tan = angle_deg_to_tan(v).map_err(|err| sand_param_err(&err))?;
            }
            "soaked_angle_deg" => {
                angles.soaked_repose_tan = angle_deg_to_tan(v).map_err(|err| sand_param_err(&err))?;
            }
            "wet_at" => angles.wet_at = v,
            "soaked_at" => angles.soaked_at = v,
            other => {
                return Err(material_err(format!("unknown material angle field `{other}`")));
            }
        }
    }
    angles.to_law_q().map_err(|err| sand_param_err(&err))?;
    Ok(Some(angles))
}

fn apply_material_overrides(
    table: &mut SandMaterialTable,
    settings: &SandSlumpSettings,
    params: &Value,
) -> Result<(), RpcError> {
    let Some(materials) = opt_object(params, "materials")? else {
        return Ok(());
    };
    for (name, entry) in materials {
        let Some(mat) = SandMaterial::from_id(name) else {
            return Err(material_err(format!(
                "unknown terrain material `{name}` (expected sand, gravel, snow, or soil)"
            )));
        };
        let base = table.resolve_material_angles(mat, settings);
        let parsed = parse_material_angles(entry, base)?;
        table
            .set_material(mat, parsed)
            .map_err(|err| sand_param_err(&err))?;
    }
    Ok(())
}

fn store_materials(world: &mut World, table: SandMaterialTable) {
    ensure_deform_resource(world);
    world
        .resource_mut::<TerrainDeformation>()
        .set_material_table(table.clone());
    world.insert_resource(table);
}

fn effective_solver(world: &World) -> SandSlumpSolverKind {
    if let Some(rt) = world.get_resource::<SandSlumpRuntime>() {
        if rt.deterministic_sim() || !rt.use_gpu() {
            return SandSlumpSolverKind::Cpu;
        }
        if rt.passes_dispatched() > 0 {
            return rt.solver();
        }
        if world.contains_resource::<GpuSandSlumpHandle>() {
            return SandSlumpSolverKind::Gpu;
        }
        return SandSlumpSolverKind::Cpu;
    }
    if world.contains_resource::<GpuSandSlumpHandle>() {
        SandSlumpSolverKind::Gpu
    } else {
        SandSlumpSolverKind::Cpu
    }
}

fn ensure_deform_resource(world: &mut World) {
    if !world.contains_resource::<TerrainDeformation>() {
        world.insert_resource(TerrainDeformation::new());
    }
}

fn current_settings(world: &World) -> SandSlumpSettings {
    if let Some(settings) = world.get_resource::<SandSlumpSettings>().copied() {
        return settings;
    }
    world
        .get_resource::<TerrainDeformation>()
        .map(TerrainDeformation::slump_settings)
        .unwrap_or_default()
}

fn current_mask(world: &World) -> Option<SandWetnessMask> {
    if let Some(mask) = world.get_resource::<SandWetnessMask>() {
        return Some(mask.clone());
    }
    world
        .get_resource::<TerrainDeformation>()
        .and_then(|deform| deform.wetness_mask().cloned())
}

fn apply_setting_overrides(settings: &mut SandSlumpSettings, params: &Value) -> Result<(), RpcError> {
    if let Some(enabled) = opt_bool(params, "enabled")? {
        settings.enabled = enabled;
    }
    if let Some(tan) = opt_f64(params, "dry_repose_tan")? {
        settings.dry_repose_tan = tan as f32;
    }
    if let Some(tan) = opt_f64(params, "wet_repose_tan")? {
        settings.wet_repose_tan = tan as f32;
    }
    if let Some(tan) = opt_f64(params, "soaked_repose_tan")? {
        settings.soaked_repose_tan = tan as f32;
    }
    if let Some(moisture) = opt_f64(params, "moisture")? {
        settings.moisture = moisture as f32;
    }
    if let Some(wet_at) = opt_f64(params, "wet_at")? {
        settings.wet_at = wet_at as f32;
    }
    if let Some(soaked_at) = opt_f64(params, "soaked_at")? {
        settings.soaked_at = soaked_at as f32;
    }
    if let Some(iterations) = opt_u64(params, "iterations")? {
        settings.iterations = u32::try_from(iterations).unwrap_or(u32::MAX);
    }
    if let Some(rate) = opt_f64(params, "rate")? {
        settings.rate = rate as f32;
    }
    Ok(())
}

fn settings_json(settings: &SandSlumpSettings) -> Value {
    json!({
        "enabled": settings.enabled,
        "dry_repose_tan": settings.dry_repose_tan,
        "wet_repose_tan": settings.wet_repose_tan,
        "soaked_repose_tan": settings.soaked_repose_tan,
        "moisture": settings.moisture,
        "wet_at": settings.wet_at,
        "soaked_at": settings.soaked_at,
        "iterations": settings.iterations,
        "rate": settings.rate,
    })
}

fn volume_json(volume: VolumeAccounting) -> Value {
    json!({
        "removed_m3": volume.removed_m3,
        "added_m3": volume.added_m3,
        "net_m3": volume.net_m3,
        "removed_mm3": volume.removed_mm3.to_string(),
        "added_mm3": volume.added_mm3.to_string(),
    })
}

fn read_center(arr: &[Value]) -> Result<[f32; 2], RpcError> {
    if arr.len() != 2 {
        return Err(coded(
            protocol::INVALID_PARAMS,
            "sand_bad_region",
            "`center` must have exactly 2 finite numbers",
        ));
    }
    let mut center = [0.0f32; 2];
    for (slot, item) in center.iter_mut().zip(arr.iter()) {
        let Some(value) = item.as_f64() else {
            return Err(coded(
                protocol::INVALID_PARAMS,
                "sand_bad_region",
                "`center` elements must be numbers",
            ));
        };
        let finite = value as f32;
        if !finite.is_finite() {
            return Err(coded(
                protocol::INVALID_PARAMS,
                "sand_bad_region",
                "`center` elements must be finite",
            ));
        }
        *slot = finite;
    }
    Ok(center)
}

fn store_settings(world: &mut World, settings: SandSlumpSettings) -> Result<(), RpcError> {
    ensure_deform_resource(world);
    world
        .resource_mut::<TerrainDeformation>()
        .set_slump_settings(settings)
        .map_err(|err| sand_tx_error(&err))?;
    world.insert_resource(settings);
    Ok(())
}

fn store_mask(world: &mut World, mask: Option<SandWetnessMask>) {
    if world.contains_resource::<TerrainDeformation>() || mask.is_some() {
        ensure_deform_resource(world);
        world
            .resource_mut::<TerrainDeformation>()
            .set_wetness_mask(mask.clone());
    }
    match mask {
        Some(mask) => {
            world.insert_resource(mask);
        }
        None => {
            world.remove_resource::<SandWetnessMask>();
        }
    }
}

fn terrain_size(world: &mut World) -> Option<(u32, u32)> {
    let entity = first_terrain(world)?;
    world
        .get::<Terrain>(entity)
        .map(|terrain| (terrain.map.width(), terrain.map.height()))
}

fn milli_sample(value: &Value) -> Result<u16, RpcError> {
    let Some(raw) = value.as_u64() else {
        return Err(wetness_err("moisture_milli entries must be integers in 0..=1000"));
    };
    u16::try_from(raw)
        .ok()
        .filter(|sample| *sample <= 1000)
        .ok_or_else(|| wetness_err("moisture_milli entries must be integers in 0..=1000"))
}

fn install_mask(world: &mut World, width: u32, height: u32, samples: Vec<u16>) -> Result<Value, RpcError> {
    if let Some((map_w, map_h)) = terrain_size(world)
        && (map_w != width || map_h != height)
    {
        return Err(wetness_err(
            "wetness mask dimensions must match the terrain grid when a terrain is present",
        ));
    }
    let mask =
        SandWetnessMask::try_new(width, height, samples).map_err(|err| wetness_err(err.to_string()))?;
    let width = mask.width;
    let height = mask.height;
    store_mask(world, Some(mask));
    Ok(json!({
        "mask_installed": true,
        "width": width,
        "height": height,
        "cleared": false,
    }))
}

fn paint_rect(
    world: &mut World,
    origin_col: u64,
    origin_row: u64,
    rect_width: u64,
    rect_height: u64,
    rect_moisture: f32,
) -> Result<Value, RpcError> {
    let Some((width, height)) = terrain_size(world) else {
        return Err(no_terrain());
    };
    if rect_width == 0 || rect_height == 0 {
        return Err(wetness_err("rect_width and rect_height must be greater than 0"));
    }
    let end_col = origin_col
        .checked_add(rect_width)
        .ok_or_else(|| wetness_err("wetness rect does not fit the terrain"))?;
    let end_row = origin_row
        .checked_add(rect_height)
        .ok_or_else(|| wetness_err("wetness rect does not fit the terrain"))?;
    if end_col > u64::from(width) || end_row > u64::from(height) {
        return Err(wetness_err("wetness rect does not fit the terrain"));
    }
    let moisture = moisture_to_milli(rect_moisture)
        .map_err(|err| coded(protocol::INVALID_PARAMS, "sand_bad_moisture", err.to_string()))?;
    let fill = moisture_to_milli(current_settings(world).moisture).unwrap_or(0);
    let mut samples = vec![fill; (width as usize).saturating_mul(height as usize)];
    for row in origin_row..end_row {
        for col in origin_col..end_col {
            let index = (row as usize) * (width as usize) + col as usize;
            samples[index] = moisture;
        }
    }
    install_mask(world, width, height, samples)
}

fn set_uniform_moisture(world: &mut World, moisture: f32) -> Result<Value, RpcError> {
    let milli = moisture_to_milli(moisture)
        .map_err(|err| coded(protocol::INVALID_PARAMS, "sand_bad_moisture", err.to_string()))?;
    let mut settings = current_settings(world);
    settings.moisture = moisture;
    store_settings(world, settings)?;
    store_mask(world, None);
    Ok(json!({
        "mask_installed": false,
        "moisture": moisture,
        "moisture_milli": milli,
        "cleared": true,
    }))
}

fn commit_or_abort(world: &mut World, tx: DeformTxId) -> Result<DeformCommit, RpcError> {
    match commit_terrain_deformation(world, tx) {
        Ok(commit) => Ok(commit),
        Err(err) => {
            if world
                .get_resource::<TerrainDeformation>()
                .and_then(|deform| deform.open_tx())
                == Some(tx)
            {
                let _ = world.resource_mut::<TerrainDeformation>().abort(tx);
            }
            Err(sand_tx_error(&err))
        }
    }
}

/// `terrain.sand_config`: set automatic slump, per-material repose, and GPU budget parameters.
/// Omitted fields keep their current values.
pub fn sand_config(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.sand_config", params, &[])?;
    let mut settings = current_settings(world);
    apply_setting_overrides(&mut settings, params)?;
    let mut materials = current_materials(world);
    apply_material_overrides(&mut materials, &settings, params)?;

    let cur_rt = world.get_resource::<SandSlumpRuntime>();
    let mut use_gpu = cur_rt.is_none_or(SandSlumpRuntime::use_gpu);
    let mut deterministic_sim = cur_rt.is_some_and(SandSlumpRuntime::deterministic_sim);
    let mut budget = cur_rt.map_or_else(SandSlumpBudget::default, SandSlumpRuntime::budget);
    let mut touch_runtime = false;

    if let Some(flag) = opt_bool(params, "use_gpu")? {
        use_gpu = flag;
        touch_runtime = true;
    }
    if let Some(flag) = opt_bool(params, "deterministic_sim")? {
        deterministic_sim = flag;
        touch_runtime = true;
    }
    if let Some(iters) = opt_u64(params, "iterations_per_frame")? {
        budget.iterations_per_frame = u32::try_from(iters).unwrap_or(u32::MAX);
        touch_runtime = true;
    }
    if let Some(cells) = opt_u64(params, "max_cells_per_frame")? {
        budget.max_cells_per_frame = u32::try_from(cells).unwrap_or(u32::MAX);
        touch_runtime = true;
    }
    budget.validate().map_err(|err| sand_param_err(&err))?;

    store_settings(world, settings)?;
    if params.get("materials").is_some()
        || world.contains_resource::<SandMaterialTable>()
        || !materials.is_default()
    {
        store_materials(world, materials.clone());
    }
    if touch_runtime {
        if !world.contains_resource::<SandSlumpRuntime>() {
            world.insert_resource(SandSlumpRuntime::default());
        }
        let mut rt = world.resource_mut::<SandSlumpRuntime>();
        rt.set_use_gpu(use_gpu);
        rt.set_deterministic_sim(deterministic_sim);
        rt.set_budget(budget).map_err(|err| sand_param_err(&err))?;
    }

    let mut body = settings_json(&settings);
    if let Some(object) = body.as_object_mut() {
        object.insert("use_gpu".into(), json!(use_gpu));
        object.insert("deterministic_sim".into(), json!(deterministic_sim));
        object.insert("iterations_per_frame".into(), json!(budget.iterations_per_frame));
        object.insert("max_cells_per_frame".into(), json!(budget.max_cells_per_frame));
        object.insert("materials".into(), materials_json(&materials, &settings));
    }
    Ok(body)
}

/// `terrain.sand_relax`: relax one disc toward the angle of repose through `TerrainDeformation`.
pub fn sand_relax(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.sand_relax", params, &[])?;
    if first_terrain(world).is_none() {
        return Err(no_terrain());
    }
    let mut settings = current_settings(world);
    apply_setting_overrides(&mut settings, params)?;
    let center_arr = opt_array(params, "center")?.ok_or_else(|| {
        coded(
            protocol::INVALID_PARAMS,
            "sand_bad_region",
            "`center` ([x, z]) is required",
        )
    })?;
    let center = read_center(center_arr)?;
    let radius_m = opt_f64(params, "radius_m")?.ok_or_else(|| {
        coded(
            protocol::INVALID_PARAMS,
            "sand_bad_region",
            "`radius_m` (> 0) is required",
        )
    })? as f32;
    let flush_collider = opt_bool(params, "flush_collider")?.unwrap_or(true);
    let flush_shore = opt_bool(params, "flush_shore")?.unwrap_or(false);
    ensure_deform_resource(world);
    let tx = world
        .resource_mut::<TerrainDeformation>()
        .begin(DeformRegion::Circle { center, radius_m })
        .map_err(|err| sand_tx_error(&err))?;
    let op = DeformOp::SandSlump {
        center,
        radius_m,
        dry_repose_tan: settings.dry_repose_tan,
        wet_repose_tan: settings.wet_repose_tan,
        soaked_repose_tan: settings.soaked_repose_tan,
        moisture: settings.moisture,
        wet_at: settings.wet_at,
        soaked_at: settings.soaked_at,
        iterations: settings.iterations,
        rate: settings.rate,
    };
    if let Err(err) = world.resource_mut::<TerrainDeformation>().submit(tx, op) {
        let _ = world.resource_mut::<TerrainDeformation>().abort(tx);
        return Err(sand_tx_error(&err));
    }
    let commit = commit_or_abort(world, tx)?;
    let chunks_rebuilt = if flush_collider && !commit.dirty_rect.is_empty() {
        flush_terrain_collider_rect(world, &commit.dirty_rect)
    } else {
        0
    };
    if flush_shore && !commit.dirty_rect.is_empty() {
        let _ = flush_terrain_shore(world);
    }
    let stats = world.resource::<TerrainDeformation>().last_slump();
    Ok(json!({
        "tx_id": commit.tx_id.0,
        "seq": commit.seq,
        "samples_changed": commit.samples_changed,
        "samples_moved": stats.map(|stats| stats.samples_moved).unwrap_or(0),
        "mass_error_mm": stats.map(|stats| stats.mass_error_mm).unwrap_or(0),
        "max_axis_drop_mm": stats.map(|stats| stats.max_axis_drop_mm).unwrap_or(0),
        "iterations_run": stats.map(|stats| stats.iterations_run).unwrap_or(0),
        "chunks_rebuilt": chunks_rebuilt,
        "digest": format!("{:016x}", commit.digest),
    }))
}

/// `terrain.sand_state`: read slump parameters, per-material angles, active windows, iterations
/// left, solver backend (`gpu` or `cpu`), GPU time, and wetness mask status.
pub fn sand_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.sand_state", params, &[])?;
    let settings = current_settings(world);
    let materials = current_materials(world);
    let mask = current_mask(world);
    let runtime = world.get_resource::<SandSlumpRuntime>();
    let (last, volume, deform_gpu_ms) = {
        let deform = world.get_resource::<TerrainDeformation>();
        (
            deform
                .and_then(TerrainDeformation::last_slump)
                .or_else(|| runtime.and_then(SandSlumpRuntime::last_stats)),
            deform.and_then(TerrainDeformation::last_commit_volume),
            deform.and_then(TerrainDeformation::last_slump_gpu_ms),
        )
    };
    let active_windows = runtime.map_or(0, SandSlumpRuntime::active_windows);
    let iterations_left = runtime.map_or(0, SandSlumpRuntime::iterations_left);
    let solver = effective_solver(world);
    let gpu_time_ms = runtime
        .and_then(SandSlumpRuntime::last_gpu_time_ms)
        .or(deform_gpu_ms);
    let use_gpu = runtime.is_none_or(SandSlumpRuntime::use_gpu);
    let deterministic_sim = runtime.is_some_and(SandSlumpRuntime::deterministic_sim);
    let budget = runtime.map_or_else(SandSlumpBudget::default, SandSlumpRuntime::budget);
    let has_terrain = first_terrain(world).is_some();
    let mut body = settings_json(&settings);
    if let Some(object) = body.as_object_mut() {
        object.insert("has_terrain".into(), json!(has_terrain));
        object.insert(
            "last_commit_volume".into(),
            volume.map(volume_json).unwrap_or(Value::Null),
        );
        object.insert(
            "mass_error_mm".into(),
            json!(last.map(|stats| stats.mass_error_mm)),
        );
        object.insert(
            "samples_moved".into(),
            json!(last.map(|stats| stats.samples_moved)),
        );
        object.insert(
            "max_axis_drop_mm".into(),
            json!(last.map(|stats| stats.max_axis_drop_mm)),
        );
        object.insert("mask_installed".into(), json!(mask.is_some()));
        object.insert("width".into(), json!(mask.as_ref().map(|mask| mask.width)));
        object.insert("height".into(), json!(mask.as_ref().map(|mask| mask.height)));
        object.insert("active_windows".into(), json!(active_windows));
        object.insert("iterations_left".into(), json!(iterations_left));
        object.insert("solver".into(), json!(solver.as_str()));
        object.insert("gpu_time_ms".into(), json!(gpu_time_ms));
        object.insert("use_gpu".into(), json!(use_gpu));
        object.insert("deterministic_sim".into(), json!(deterministic_sim));
        object.insert("iterations_per_frame".into(), json!(budget.iterations_per_frame));
        object.insert("max_cells_per_frame".into(), json!(budget.max_cells_per_frame));
        object.insert("materials".into(), materials_json(&materials, &settings));
    }
    Ok(body)
}

/// `terrain.sand_wetness`: install, paint, or clear the moisture mask, or set uniform moisture.
pub fn sand_wetness(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    check_known_and_types("terrain.sand_wetness", params, &[])?;
    if opt_bool(params, "clear")? == Some(true) {
        store_mask(world, None);
        return Ok(json!({ "mask_installed": false, "cleared": true }));
    }
    if let Some(samples) = opt_array(params, "moisture_milli")? {
        let width = opt_u64(params, "width")?
            .ok_or_else(|| wetness_err("`width` is required with moisture_milli"))?;
        let height = opt_u64(params, "height")?
            .ok_or_else(|| wetness_err("`height` is required with moisture_milli"))?;
        let width = u32::try_from(width).map_err(|_| wetness_err("`width` does not fit u32"))?;
        let height = u32::try_from(height).map_err(|_| wetness_err("`height` does not fit u32"))?;
        let mut moisture = Vec::with_capacity(samples.len());
        for sample in samples {
            moisture.push(milli_sample(sample)?);
        }
        return install_mask(world, width, height, moisture);
    }
    let origin_col = opt_u64(params, "origin_col")?;
    let origin_row = opt_u64(params, "origin_row")?;
    let rect_width = opt_u64(params, "rect_width")?;
    let rect_height = opt_u64(params, "rect_height")?;
    let rect_moisture = opt_f64(params, "rect_moisture")?;
    let rect_count = [
        origin_col.is_some(),
        origin_row.is_some(),
        rect_width.is_some(),
        rect_height.is_some(),
        rect_moisture.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    if rect_count > 0 {
        let (Some(origin_col), Some(origin_row), Some(rect_width), Some(rect_height), Some(rect_moisture)) =
            (origin_col, origin_row, rect_width, rect_height, rect_moisture)
        else {
            return Err(wetness_err(
                "origin_col, origin_row, rect_width, rect_height, and rect_moisture must be set together",
            ));
        };
        return paint_rect(
            world,
            origin_col,
            origin_row,
            rect_width,
            rect_height,
            rect_moisture as f32,
        );
    }
    if let Some(moisture) = opt_f64(params, "moisture")? {
        return set_uniform_moisture(world, moisture as f32);
    }
    Err(wetness_err(
        "pass clear, moisture_milli with width and height, a wetness rect, or moisture",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LocalReply, call_local};
    use regia_terrain::{CdlodConfig, DeformOp, DeformRegion, FalloffProfile, TerrainLayers};

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        match call_local(world, method, params, None) {
            LocalReply::Done(result) => result,
            LocalReply::Pending(_) => panic!("{method} unexpectedly deferred"),
        }
    }

    fn regia_code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    }

    fn spawn_terrain(world: &mut World) {
        let side = 65u32;
        let hf = regia_asset::Heightfield {
            width: side,
            height: side,
            samples: vec![32768; (side * side) as usize],
        };
        let terrain = Terrain::new(
            &hf,
            64.0,
            100.0,
            -50.0,
            CdlodConfig::default(),
            5,
            TerrainLayers::default(),
        )
        .expect("terrain");
        world.spawn(terrain);
    }

    #[test]
    fn sand_methods_config_relax_wetness_and_keep_mass() {
        let mut world = World::new();
        world.init_resource::<Time>();
        let gated = call(
            &mut world,
            "terrain.sand_config",
            json!({ "dry_repose_tan": -1.0 }),
        )
        .expect_err("gate");
        assert_eq!(regia_code(&gated), "F0002");
        let bad = sand_config(&mut world, &json!({ "dry_repose_tan": -1.0 })).expect_err("bad angle");
        assert_eq!(regia_code(&bad), "sand_bad_angle");

        let configured =
            call(&mut world, "terrain.sand_config", json!({ "enabled": false })).expect("config");
        assert_eq!(configured["enabled"], false);
        let state = call(&mut world, "terrain.sand_state", json!({})).expect("state");
        assert_eq!(state["enabled"], false);
        assert_eq!(state["has_terrain"], false);
        assert_eq!(state["mask_installed"], false);

        let missing = call(
            &mut world,
            "terrain.sand_relax",
            json!({ "center": [0.0, 0.0], "radius_m": 2.0 }),
        )
        .expect_err("no terrain");
        assert_eq!(regia_code(&missing), "F0003");
        let rect = call(
            &mut world,
            "terrain.sand_wetness",
            json!({
                "origin_col": 0,
                "origin_row": 0,
                "rect_width": 2,
                "rect_height": 2,
                "rect_moisture": 0.2
            }),
        )
        .expect_err("rect needs terrain");
        assert_eq!(regia_code(&rect), "F0003");
        let uniform = call(&mut world, "terrain.sand_wetness", json!({ "moisture": 0.2 })).expect("uniform");
        assert_eq!(uniform["mask_installed"], false);
        assert_eq!(uniform["cleared"], true);

        spawn_terrain(&mut world);
        let begin = call(&mut world, "terrain.deform_begin", json!({})).expect("begin");
        let tx_id = begin["tx_id"].as_u64().expect("tx");
        let open = call(
            &mut world,
            "terrain.sand_relax",
            json!({ "center": [0.0, 0.0], "radius_m": 2.0 }),
        )
        .expect_err("tx open");
        assert_eq!(regia_code(&open), "deform_tx_open");
        world
            .resource_mut::<TerrainDeformation>()
            .abort(DeformTxId(tx_id))
            .expect("abort");

        let tx = world
            .resource_mut::<TerrainDeformation>()
            .begin(DeformRegion::Full)
            .expect("dig begin");
        world
            .resource_mut::<TerrainDeformation>()
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 2.0,
                    depth_m: 2.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("dig");
        commit_terrain_deformation(&mut world, tx).expect("dig commit");
        let relaxed = call(
            &mut world,
            "terrain.sand_relax",
            json!({ "center": [0.0, 0.0], "radius_m": 12.0, "iterations": 64 }),
        )
        .expect("relax");
        assert!(relaxed["samples_moved"].as_u64().expect("moved") > 0);
        assert_eq!(relaxed["mass_error_mm"], 0);

        let painted = call(
            &mut world,
            "terrain.sand_wetness",
            json!({
                "origin_col": 30,
                "origin_row": 30,
                "rect_width": 4,
                "rect_height": 4,
                "rect_moisture": 1.0
            }),
        )
        .expect("paint");
        assert_eq!(painted["mask_installed"], true);
        let masked = call(&mut world, "terrain.sand_state", json!({})).expect("masked state");
        assert_eq!(masked["mask_installed"], true);
        let cleared = call(&mut world, "terrain.sand_wetness", json!({ "clear": true })).expect("clear");
        assert_eq!(cleared["mask_installed"], false);
        let after = call(&mut world, "terrain.sand_state", json!({})).expect("cleared state");
        assert_eq!(after["mask_installed"], false);

        regia_terrain::restore_terrain_deformation(&mut world, 0).expect("restore");
        assert!(!world.resource::<TerrainDeformation>().slump_settings().enabled);
        call(&mut world, "terrain.sand_config", json!({ "enabled": true })).expect("enable");
        let tx = world
            .resource_mut::<TerrainDeformation>()
            .begin(DeformRegion::Full)
            .expect("auto begin");
        world
            .resource_mut::<TerrainDeformation>()
            .submit(
                tx,
                DeformOp::Dig {
                    center: [0.0, 0.0],
                    radius_m: 2.0,
                    depth_m: 2.0,
                    falloff: FalloffProfile::Flat,
                },
            )
            .expect("auto dig");
        commit_terrain_deformation(&mut world, tx).expect("auto commit");
        let entry = &world.resource::<TerrainDeformation>().journal()[0];
        assert_eq!(entry.ops.len(), 2);
        assert!(
            world
                .resource::<TerrainDeformation>()
                .last_slump()
                .expect("auto")
                .mass_error_mm
                == 0
        );
    }

    #[test]
    fn sand_config_materials_and_state_runtime_fields() {
        let mut world = World::new();
        world.init_resource::<Time>();
        world.insert_resource(SandSlumpRuntime::default());

        let configured = call(
            &mut world,
            "terrain.sand_config",
            json!({
                "use_gpu": true,
                "iterations_per_frame": 6,
                "max_cells_per_frame": 16384,
                "materials": {
                    "sand": { "dry_angle_deg": 34.0 },
                    "gravel": { "dry_repose_tan": 0.8 },
                    "snow": { "dry_repose_tan": 1.0 },
                    "soil": { "dry_repose_tan": 0.9 }
                }
            }),
        )
        .expect("material config");
        assert_eq!(configured["use_gpu"], true);
        assert_eq!(configured["iterations_per_frame"], 6);
        assert_eq!(configured["max_cells_per_frame"], 16384);
        assert_eq!(configured["materials"]["snow"]["override"], true);
        assert_eq!(
            configured["materials"]["gravel"]["dry_repose_tan"],
            json!(0.8_f32)
        );

        let state = call(&mut world, "terrain.sand_state", json!({})).expect("state");
        assert_eq!(state["active_windows"], 0);
        assert_eq!(state["iterations_left"], 0);
        assert_eq!(state["solver"], "cpu");
        assert!(state["gpu_time_ms"].is_null());
        assert_eq!(state["iterations_per_frame"], 6);
        assert_eq!(state["max_cells_per_frame"], 16384);
        assert_eq!(state["materials"]["soil"]["override"], true);

        // Unknown material returns sand_bad_material.
        let bad_mat = sand_config(
            &mut world,
            &json!({ "materials": { "obsidian": { "dry_repose_tan": 1.0 } } }),
        )
        .expect_err("bad material");
        assert_eq!(regia_code(&bad_mat), "sand_bad_material");

        // Out-of-range budget returns sand_bad_budget.
        let bad_budget =
            sand_config(&mut world, &json!({ "max_cells_per_frame": 16 })).expect_err("bad budget");
        assert_eq!(regia_code(&bad_budget), "sand_bad_budget");

        // Clearing one material with null returns it to inheriting global values.
        let cleared = call(
            &mut world,
            "terrain.sand_config",
            json!({ "materials": { "snow": null } }),
        )
        .expect("clear snow");
        assert_eq!(cleared["materials"]["snow"]["override"], false);
    }
}
