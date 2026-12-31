// SPDX-License-Identifier: MPL-2.0
//! The pipeline half of `mesh.bake_maps`, `mesh.bake_batch` and the sidecar stale check
//! (ADR-15356, ADR-16813).
//!
//! `regia_agent` ships in runtime builds and must not depend on this crate. A host that
//! links both (the editor) installs [`agent_bake`], [`agent_bake_batch`] and [`agent_stale`] as
//! `regia_agent::MeshBakeHook`. They take plain JSON and answer JSON, or `(code, message)`.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use serde_json::{Map, Value, json};

use super::batch::{parse_batch_manifest, run_batch};
use super::engine::GpuDevice;
use super::{
    BakeControl, BakeError, BakeMesh, BakeOutput, BakeSettings, BakeTarget, CageMode, ERR_BAD_PARAMS,
    ERR_CANCELLED, ERR_IO, ERR_TOO_LARGE, MAX_TRIS, MapFormat, MapKind, NameMatch, RayDirection, SkewBase,
    SkewCorrection, SkewMap, bake_metadata, bake_to_dir, content_hash, link_is_stale, parse_obj, read_link,
};

/// Cap of a single agent bake. Batches and the library allow [`super::MAX_RESOLUTION`].
const AGENT_MAX_RESOLUTION: u32 = 4096;
const ERR_NO_DEVICE: &str = "mesh_bake_no_device";

/// An answer, or the stable error code and the message.
type HostAnswer = Result<Value, (&'static str, String)>;

fn bad(message: impl Into<String>) -> BakeError {
    BakeError::new(ERR_BAD_PARAMS, message)
}

fn coded(error: BakeError) -> (&'static str, String) {
    (error.code, error.message)
}

/// Bake from the agent JSON object.
///
/// `done`, `total` and `cancel` are the job counters. An inline `low` or `high` object is the
/// mesh; `low_path` or `high_path` is read as OBJ only when that object is absent. When both
/// are set, the path is the sidecar label. The returned object has no `job` field.
///
/// # Errors
///
/// `mesh_bake_bad_params`, `mesh_bake_too_large`, `mesh_bake_no_device`, `mesh_bake_cancelled`,
/// `mesh_bake_gpu`, `mesh_bake_io`, `mesh_bake_failed`.
pub fn agent_bake(
    params: &Value,
    done: Arc<AtomicU32>,
    total: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
) -> HostAnswer {
    bake_json(params, done, total, cancel).map_err(coded)
}

/// Run a batch from the agent JSON object: `manifest` (an object) or `manifest_path`, and an
/// optional `report_path`. Relative paths in a manifest file start at its directory, those of an
/// inline manifest at the project directory supplied by the agent. Standalone callers
/// can omit the base to use the working directory.
///
/// # Errors
///
/// `mesh_bake_bad_params`, `mesh_bake_cancelled`, `mesh_bake_io`. A failed item does not fail the
/// batch; its report entry holds the code.
pub fn agent_bake_batch(
    params: &Value,
    done: Arc<AtomicU32>,
    total: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
) -> HostAnswer {
    batch_json(params, done, total, cancel).map_err(coded)
}

/// `true` when `link` names a sidecar whose recorded high-mesh hash differs.
///
/// No `link` answers `false`. `high_hash` is a decimal `u64`. `high_path` is an OBJ hashed
/// when `high_hash` is absent.
///
/// # Errors
///
/// `mesh_bake_bad_params`, `mesh_bake_io`.
pub fn agent_stale(params: &Value) -> Result<bool, (&'static str, String)> {
    stale(params).map_err(coded)
}

fn bake_json(
    params: &Value,
    done: Arc<AtomicU32>,
    total: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
) -> Result<Value, BakeError> {
    if !params.is_object() && !params.is_null() {
        return Err(bad("params must be an object"));
    }
    if let Some(path) = opt_str(params, "low_path")? {
        check_path(path)?;
    }
    if let Some(path) = opt_str(params, "high_path")? {
        check_path(path)?;
    }
    let low = mesh_param(params, "low", "low_path")?;
    let high = mesh_param(params, "high", "high_path")?;
    let (settings, gpu) = settings_from_json(params, &low, Path::new(""), AGENT_MAX_RESOLUTION)?;
    let out_dir = opt_str(params, "out_dir")?;
    if let Some(dir) = out_dir {
        check_path(dir)?;
    }
    let mesh_path = opt_str(params, "mesh_path")?;
    if let Some(path) = mesh_path {
        check_path(path)?;
    }
    let high_path = opt_str(params, "_mesh_high_label")?
        .or(opt_str(params, "high_path")?)
        .unwrap_or("high");
    if cancel.load(Ordering::Acquire) {
        return Err(BakeError::new(ERR_CANCELLED, "stopped before the first texel"));
    }
    let control = BakeControl::from_shared(cancel, done, total);
    let (output, textures) = with_device(gpu, |device| match out_dir {
        Some(dir) => {
            let target = BakeTarget {
                dir: Path::new(dir),
                mesh_path: mesh_path.unwrap_or("low"),
                high_path,
            };
            bake_to_dir(&low, &high, &settings, Some(&control), device, &target)
                .map(|(output, written)| (output, written.textures))
        }
        None => bake_metadata(&low, &high, &settings, Some(&control), device).map(|o| (o, Vec::new())),
    })?;
    let maps: Vec<Value> = settings
        .maps
        .iter()
        .map(|kind| {
            json!({
                "kind": kind.as_str(),
                "width": settings.resolution,
                "height": settings.resolution,
                "channels": kind.channels(),
                "format": settings.format.as_str(),
            })
        })
        .collect();
    let outputs: Vec<Value> = textures
        .iter()
        .map(|(kind, path)| json!({ "kind": kind.as_str(), "path": path.display().to_string() }))
        .collect();
    let texels = settings.resolution * settings.resolution;
    Ok(json!({
        "state": "done",
        "running": false,
        "done": texels,
        "total": texels,
        "device": output.device,
        "resolution": settings.resolution,
        "covered_texels": output.covered_texels,
        "missed_texels": output.missed_texels,
        "missed": output.missed,
        "maps": maps,
        "height": height_json(&output),
        "parts": parts_json(&output),
        "stale": false,
        "outputs": outputs,
        "reason": Value::Null,
    }))
}

fn batch_json(
    params: &Value,
    done: Arc<AtomicU32>,
    total: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
) -> Result<Value, BakeError> {
    let (text, base) = match (params.get("manifest"), opt_str(params, "manifest_path")?) {
        (None | Some(Value::Null), Some(path)) => {
            check_path(path)?;
            let base = Path::new(path)
                .parent()
                .map_or_else(PathBuf::new, Path::to_path_buf);
            (read_text(Path::new(""), path)?, base)
        }
        (Some(manifest @ Value::Object(_)), None) => (
            manifest.to_string(),
            PathBuf::from(opt_str(params, "_mesh_base")?.unwrap_or_default()),
        ),
        _ => return Err(bad("give either manifest (an object) or manifest_path")),
    };
    let report_path = opt_str(params, "report_path")?;
    if let Some(path) = report_path {
        check_path(path)?;
    }
    let manifest = parse_batch_manifest(&text)?;
    let control = BakeControl::from_shared(cancel, done, total);
    let report = run_batch(&manifest, &base, Some(&control))?;
    if let Some(path) = report_path {
        report.write(Path::new(path))?;
    }
    let total = control.total.load(Ordering::Relaxed);
    Ok(json!({
        "state": "done",
        "running": false,
        "done": total,
        "total": total,
        "baked": report.baked,
        "failed": report.failed,
        "report": report.to_json(),
        "report_path": report_path,
        "reason": Value::Null,
    }))
}

/// `{range, measured}` of a baked height map, or null.
pub(super) fn height_json(output: &BakeOutput) -> Value {
    output.height.as_ref().map_or(
        Value::Null,
        |h| json!({ "range": h.range, "measured": h.measured }),
    )
}

/// Part pairing, or null when parts were not matched.
pub(super) fn parts_json(output: &BakeOutput) -> Value {
    output.parts.as_ref().map_or(Value::Null, |p| {
        json!({
            "matched": p.matched,
            "unmatched_low": p.unmatched_low,
            "unmatched_high": p.unmatched_high,
        })
    })
}

/// Call `bake` with the shared headless device, or with `None` for a CPU bake.
pub(super) fn with_device<T>(
    gpu: bool,
    bake: impl FnOnce(Option<GpuDevice<'_>>) -> Result<T, BakeError>,
) -> Result<T, BakeError> {
    if !gpu {
        return bake(None);
    }
    let shared = regia_render::RenderDevice::shared_headless()
        .map_err(|error| BakeError::new(ERR_NO_DEVICE, format!("headless device: {error}")))?;
    bake(Some((&shared.device, &shared.queue)))
}

/// Read the bake settings from a JSON object. Relative paths start at `base`. The second value
/// is `true` for a GPU bake.
pub(super) fn settings_from_json(
    params: &Value,
    low: &BakeMesh,
    base: &Path,
    max_resolution: u32,
) -> Result<(BakeSettings, bool), BakeError> {
    let defaults = BakeSettings::default();
    let resolution = u32_param(params, "resolution")?.unwrap_or(defaults.resolution);
    if !(1..=max_resolution).contains(&resolution) {
        return Err(bad(format!(
            "resolution {resolution} is outside 1..={max_resolution}"
        )));
    }
    let gpu = match opt_str(params, "device")? {
        None | Some("cpu") => false,
        Some("gpu") => true,
        Some(other) => return Err(bad(format!("device {other} is not cpu or gpu"))),
    };
    let float = |key: &str, default: f32| f32_param(params, key).map(|v| v.unwrap_or(default));
    let settings = BakeSettings {
        maps: map_list(params)?,
        resolution,
        format: match opt_str(params, "format")? {
            None => defaults.format,
            Some(name) => MapFormat::parse(name).ok_or_else(|| bad(format!("unknown format {name}")))?,
        },
        cage: cage_param(params, low, base)?,
        front: float("front", defaults.front)?,
        rear: float("rear", defaults.rear)?,
        max_ray_distance: float("max_ray_distance", defaults.max_ray_distance)?,
        padding: u32_param(params, "padding")?.unwrap_or(defaults.padding),
        ao_rays: u32_param(params, "ao_rays")?.unwrap_or(defaults.ao_rays),
        ao_distance: float("ao_distance", defaults.ao_distance)?,
        curvature_radius: float("curvature_radius", defaults.curvature_radius)?,
        thickness_distance: float("thickness_distance", defaults.thickness_distance)?,
        world_from_object: match params.get("world_from_object") {
            None | Some(Value::Null) => defaults.world_from_object,
            Some(matrix) => matrix16(matrix)?,
        },
        height_range: height_range_param(params)?,
        match_by_name: name_match_param(params)?,
        ray_direction: match opt_str(params, "ray_direction")? {
            None => RayDirection::default(),
            Some(name) => RayDirection::parse(name)
                .ok_or_else(|| bad(format!("ray_direction {name} is not shading or averaged")))?,
        },
        skew: skew_param(params, base)?,
    };
    Ok((settings, gpu))
}

fn height_range_param(params: &Value) -> Result<Option<[f32; 2]>, BakeError> {
    match params.get("height_range") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) if items.len() == 2 => Ok(Some([
            finite_f32(&items[0], "height_range")?,
            finite_f32(&items[1], "height_range")?,
        ])),
        Some(_) => Err(bad("height_range must be two numbers")),
    }
}

fn name_match_param(params: &Value) -> Result<Option<NameMatch>, BakeError> {
    let (low, high) = (opt_str(params, "low_suffix")?, opt_str(params, "high_suffix")?);
    if !bool_param(params, "match_by_name")?.unwrap_or(false) {
        if low.is_some() || high.is_some() {
            return Err(bad("low_suffix and high_suffix need match_by_name"));
        }
        return Ok(None);
    }
    let defaults = NameMatch::default();
    Ok(Some(NameMatch {
        low_suffix: low.map_or(defaults.low_suffix, str::to_string),
        high_suffix: high.map_or(defaults.high_suffix, str::to_string),
    }))
}

fn skew_param(params: &Value, base: &Path) -> Result<Option<SkewCorrection>, BakeError> {
    let skew = match params.get("skew") {
        None | Some(Value::Null) => return Ok(None),
        Some(skew @ Value::Object(map)) => {
            const KEYS: [&str; 5] = [
                "base",
                "edge_protection",
                "edge_distance",
                "edge_contrast",
                "map_path",
            ];
            if let Some(key) = map.keys().find(|k| !KEYS.contains(&k.as_str())) {
                return Err(bad(format!("unknown skew field {key}")));
            }
            skew
        }
        Some(_) => return Err(bad("skew must be an object")),
    };
    let defaults = SkewCorrection::default();
    Ok(Some(SkewCorrection {
        base: match opt_str(skew, "base")? {
            None => defaults.base,
            Some(name) => SkewBase::parse(name)
                .ok_or_else(|| bad(format!("skew base {name} is not mesh or triangle")))?,
        },
        edge_protection: bool_param(skew, "edge_protection")?.unwrap_or(defaults.edge_protection),
        edge_distance: f32_param(skew, "edge_distance")?.unwrap_or(defaults.edge_distance),
        edge_contrast: f32_param(skew, "edge_contrast")?.unwrap_or(defaults.edge_contrast),
        map: match opt_str(skew, "map_path")? {
            None => None,
            Some(path) => {
                check_path(path)?;
                Some(SkewMap::read(&base.join(path))?)
            }
        },
    }))
}

fn bool_param(params: &Value, key: &str) -> Result<Option<bool>, BakeError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(bad(format!("{key} must be true or false"))),
    }
}

fn read_text(base: &Path, path: &str) -> Result<String, BakeError> {
    std::fs::read_to_string(base.join(path)).map_err(|e| BakeError::new(ERR_IO, format!("read {path}: {e}")))
}

/// Read one OBJ below `base`.
pub(super) fn read_mesh(base: &Path, path: &str) -> Result<BakeMesh, BakeError> {
    check_path(path)?;
    parse_obj(&read_text(base, path)?)
}

fn stale(params: &Value) -> Result<bool, BakeError> {
    let Some(link_path) = opt_str(params, "link")? else {
        return Ok(false);
    };
    check_path(link_path)?;
    let link = read_link(Path::new(link_path))?;
    if let Some(text) = opt_str(params, "high_hash")? {
        let hash = text
            .parse::<u64>()
            .map_err(|_| bad("high_hash is not a decimal u64"))?;
        return Ok(link_is_stale(&link, hash));
    }
    if let Some(path) = opt_str(params, "high_path")? {
        let mesh = read_mesh(Path::new(""), path)?;
        return Ok(link_is_stale(&link, content_hash(&mesh.positions)));
    }
    Ok(false)
}

fn mesh_param(params: &Value, object_key: &str, path_key: &str) -> Result<BakeMesh, BakeError> {
    if let Some(Value::Object(map)) = params.get(object_key) {
        return mesh_from_object(map);
    }
    if params.get(object_key).is_some_and(|value| !value.is_null()) {
        return Err(bad(format!("{object_key} must be an object")));
    }
    if let Some(path) = opt_str(params, path_key)? {
        return read_mesh(Path::new(""), path);
    }
    Err(bad(format!("{object_key} or {path_key} is required")))
}

fn mesh_from_object(map: &Map<String, Value>) -> Result<BakeMesh, BakeError> {
    let positions = match map.get("positions") {
        Some(value) => vec3_list(value, "positions")?,
        None => return Err(bad("positions is required")),
    };
    if positions.is_empty() || positions.len() > 600_000 {
        return Err(BakeError::new(
            ERR_TOO_LARGE,
            "positions is empty or above 600000",
        ));
    }
    let indices = match map.get("indices") {
        Some(value) => u32_list(value, "indices")?,
        None if positions.len().is_multiple_of(3) => {
            (0..u32::try_from(positions.len()).unwrap_or(0)).collect()
        }
        None => return Err(bad("indices is required")),
    };
    if indices.is_empty() {
        return Err(bad("indices is empty"));
    }
    if !indices.len().is_multiple_of(3) {
        return Err(bad("index count is not a multiple of 3"));
    }
    if indices.len() / 3 > usize::try_from(MAX_TRIS).unwrap_or(usize::MAX) {
        return Err(BakeError::new(ERR_TOO_LARGE, "too many triangles"));
    }
    let normals = optional_vec3(map, "normals")?;
    let uvs = optional_vec2(map, "uvs")?;
    let colors = optional_vec4(map, "colors")?;
    let material_ids = match map.get("material_ids") {
        Some(value) => u32_list(value, "material_ids")?,
        None => Vec::new(),
    };
    let vertex_count = u32::try_from(positions.len()).unwrap_or(u32::MAX);
    if indices.iter().any(|index| *index >= vertex_count) {
        return Err(bad("an index is past the vertex list"));
    }
    let parts = match map.get("parts") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(names)) => names
            .iter()
            .map(|n| {
                n.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| bad("parts must be strings"))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(bad("parts must be an array of names")),
    };
    let triangle_parts = match map.get("triangle_parts") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => u32_list(value, "triangle_parts")?,
    };
    Ok(BakeMesh {
        positions,
        normals,
        uvs,
        indices,
        material_ids,
        colors,
        parts,
        triangle_parts,
        ..BakeMesh::default()
    })
}

fn map_list(params: &Value) -> Result<Vec<MapKind>, BakeError> {
    let Some(items) = params.get("maps").and_then(Value::as_array) else {
        return Err(bad("maps must be an array of map names"));
    };
    if items.is_empty() {
        return Err(bad("maps is empty"));
    }
    let mut maps = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(bad("a map name must be a string"));
        };
        let Some(kind) = MapKind::parse(name) else {
            return Err(bad(format!("unknown map {name}")));
        };
        maps.push(kind);
    }
    Ok(maps)
}

fn cage_param(params: &Value, low: &BakeMesh, base: &Path) -> Result<CageMode, BakeError> {
    let path = opt_str(params, "cage_path")?;
    match params.get("cage") {
        None | Some(Value::Null) => match path {
            None => Ok(CageMode::Auto),
            Some(path) => read_mesh(base, path).map(|mesh| CageMode::User(Box::new(mesh))),
        },
        Some(_) if path.is_some() => Err(bad("give either cage or cage_path")),
        Some(Value::String(text)) if text == "auto" => Ok(CageMode::Auto),
        Some(Value::String(other)) => Err(bad(format!("cage {other} is not auto or a mesh object"))),
        Some(Value::Object(map)) => {
            let mesh = mesh_from_object(map)?;
            if mesh.positions.len() != low.positions.len() {
                return Err(bad("cage vertex count does not match the low mesh"));
            }
            Ok(CageMode::User(Box::new(mesh)))
        }
        Some(_) => Err(bad("cage must be \"auto\" or a mesh object")),
    }
}

fn matrix16(value: &Value) -> Result<[f32; 16], BakeError> {
    let Some(items) = value.as_array() else {
        return Err(bad("world_from_object must be 16 numbers"));
    };
    if items.len() != 16 {
        return Err(bad("world_from_object must be 16 numbers"));
    }
    let mut matrix = [0.0; 16];
    for (i, item) in items.iter().enumerate() {
        let Some(number) = item.as_f64() else {
            return Err(bad("world_from_object must be 16 numbers"));
        };
        if !number.is_finite() {
            return Err(bad("world_from_object is not finite"));
        }
        matrix[i] = number as f32;
    }
    Ok(matrix)
}

fn vec3_list(value: &Value, what: &str) -> Result<Vec<[f32; 3]>, BakeError> {
    let Some(items) = value.as_array() else {
        return Err(bad(format!("{what} must be an array")));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        out.push(vec3(item, what)?);
    }
    Ok(out)
}

fn vec3(value: &Value, what: &str) -> Result<[f32; 3], BakeError> {
    let Some(items) = value.as_array() else {
        return Err(bad(format!("{what} entries must be arrays")));
    };
    if items.len() != 3 {
        return Err(bad(format!("{what} entries must have 3 numbers")));
    }
    let mut point = [0.0; 3];
    for (i, item) in items.iter().enumerate() {
        point[i] = finite_f32(item, what)?;
    }
    Ok(point)
}

fn optional_vec3(map: &Map<String, Value>, key: &str) -> Result<Vec<[f32; 3]>, BakeError> {
    match map.get(key) {
        Some(value) if !value.is_null() => vec3_list(value, key),
        _ => Ok(Vec::new()),
    }
}

fn optional_vec2(map: &Map<String, Value>, key: &str) -> Result<Vec<[f32; 2]>, BakeError> {
    let Some(value) = map.get(key).filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(bad(format!("{key} must be an array")));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(pair) = item.as_array() else {
            return Err(bad(format!("{key} entries must be arrays")));
        };
        if pair.len() != 2 {
            return Err(bad(format!("{key} entries must have 2 numbers")));
        }
        out.push([finite_f32(&pair[0], key)?, finite_f32(&pair[1], key)?]);
    }
    Ok(out)
}

fn optional_vec4(map: &Map<String, Value>, key: &str) -> Result<Vec<[f32; 4]>, BakeError> {
    let Some(value) = map.get(key).filter(|value| !value.is_null()) else {
        return Ok(Vec::new());
    };
    let Some(items) = value.as_array() else {
        return Err(bad(format!("{key} must be an array")));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(nums) = item.as_array() else {
            return Err(bad(format!("{key} entries must be arrays")));
        };
        if nums.len() != 4 {
            return Err(bad(format!("{key} entries must have 4 numbers")));
        }
        out.push([
            finite_f32(&nums[0], key)?,
            finite_f32(&nums[1], key)?,
            finite_f32(&nums[2], key)?,
            finite_f32(&nums[3], key)?,
        ]);
    }
    Ok(out)
}

fn u32_list(value: &Value, what: &str) -> Result<Vec<u32>, BakeError> {
    let Some(items) = value.as_array() else {
        return Err(bad(format!("{what} must be an array")));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(number) = item.as_u64() else {
            return Err(bad(format!("{what} entries must be non-negative integers")));
        };
        let Some(index) = u32::try_from(number).ok() else {
            return Err(bad(format!("{what} entry does not fit in u32")));
        };
        out.push(index);
    }
    Ok(out)
}

fn finite_f32(value: &Value, what: &str) -> Result<f32, BakeError> {
    let Some(number) = value.as_f64() else {
        return Err(bad(format!("{what} must be numbers")));
    };
    if !number.is_finite() {
        return Err(bad(format!("{what} is not finite")));
    }
    Ok(number as f32)
}

fn u32_param(params: &Value, key: &str) -> Result<Option<u32>, BakeError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => {
            let Some(value) = number.as_u64() else {
                return Err(bad(format!("{key} must be a non-negative integer")));
            };
            u32::try_from(value)
                .map(Some)
                .map_err(|_| bad(format!("{key} does not fit in u32")))
        }
        Some(_) => Err(bad(format!("{key} must be an integer"))),
    }
}

fn f32_param(params: &Value, key: &str) -> Result<Option<f32>, BakeError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => finite_f32(value, key).map(Some),
    }
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, BakeError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(bad(format!("{key} must be a string"))),
    }
}

pub(super) fn check_path(text: &str) -> Result<(), BakeError> {
    if text.is_empty() || text.contains('\0') {
        return Err(bad("path is empty or contains NUL"));
    }
    if Path::new(text)
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(bad("path must not contain .."));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_bake_returns_a_cpu_normal() {
        let params = json!({
            "low": {
                "positions": [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                "uvs": [[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
                "indices": [0, 1, 2]
            },
            "high": {
                "positions": [[0.0, 0.0, 0.1], [1.0, 0.0, 0.1], [0.0, 1.0, 0.1]],
                "indices": [0, 1, 2]
            },
            "maps": ["normal"],
            "resolution": 8,
            "padding": 0,
            "device": "cpu"
        });
        let done = Arc::new(AtomicU32::new(0));
        let total = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let value = agent_bake(&params, done, total, cancel)
            .unwrap_or_else(|(code, message)| panic!("{code}: {message}"));
        assert_eq!(value["device"], "cpu");
        assert_eq!(value["state"], "done");
        assert!(value["covered_texels"].as_u64().unwrap_or(0) > 0);
        let fresh = agent_stale(&json!({})).unwrap_or_else(|(code, message)| panic!("{code}: {message}"));
        assert!(!fresh);
    }
}
