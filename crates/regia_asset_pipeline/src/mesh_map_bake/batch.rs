// SPDX-License-Identifier: MPL-2.0
//! Batch bakes: a manifest of mesh pairs in, one directory per pair and a report out.
//!
//! The items run in manifest order and each bake uses every core, so the memory of a batch is
//! that of its largest item. The report holds no time and its paths are relative to the output root:
//! the same manifest and meshes give the same bytes.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::host::{check_path, height_json, parts_json, read_mesh, settings_from_json, with_device};
use super::{
    BakeControl, BakeError, BakeTarget, ERR_BAD_PARAMS, ERR_CANCELLED, ERR_FAILED, MAX_RESOLUTION,
    bake_to_dir, write_atomic,
};

/// Registry name of the batch manifest and its report (ADR-16813).
pub const BATCH_FORMAT: &str = "meshbakebatch";
/// Current manifest and report version. Version 1 is the first version.
pub const BATCH_FORMAT_VERSION: u32 = 1;

const MAX_ITEMS: usize = 4096;
const MAX_BYTES: usize = 16 << 20;
/// Settings that a manifest may set, with the names and meaning of `mesh.bake_maps`.
const SETTINGS: [&str; 20] = [
    "ao_distance",
    "ao_rays",
    "cage_path",
    "curvature_radius",
    "device",
    "format",
    "front",
    "height_range",
    "high_suffix",
    "low_suffix",
    "maps",
    "match_by_name",
    "max_ray_distance",
    "padding",
    "ray_direction",
    "rear",
    "resolution",
    "skew",
    "thickness_distance",
    "world_from_object",
];

/// Batch input.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchManifest {
    /// Always [`BATCH_FORMAT`].
    pub format: String,
    /// Always [`BATCH_FORMAT_VERSION`].
    pub version: u32,
    /// Output root. Item `name` writes to `out_dir/name`.
    pub out_dir: String,
    /// Settings of every item, with the names of `mesh.bake_maps`.
    #[serde(default)]
    pub defaults: Map<String, Value>,
    /// Mesh pairs, baked in this order.
    pub items: Vec<BatchItem>,
}

/// One mesh pair of a batch.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchItem {
    /// Output directory name: ASCII letters, digits, `_`, `-` and `.`, not starting with `.`.
    pub name: String,
    /// Low mesh, OBJ.
    pub low_path: String,
    /// High mesh, OBJ.
    pub high_path: String,
    /// Settings that replace the defaults, key by key.
    #[serde(default)]
    pub settings: Map<String, Value>,
}

/// Batch output.
#[derive(Clone, Debug, Serialize)]
pub struct BatchReport {
    /// Always [`BATCH_FORMAT`].
    pub format: &'static str,
    /// Always [`BATCH_FORMAT_VERSION`].
    pub version: u32,
    /// Items that baked.
    pub baked: u32,
    /// Items that failed.
    pub failed: u32,
    /// One entry per item, in manifest order.
    pub items: Vec<BatchItemReport>,
}

/// Result of one item.
#[derive(Clone, Debug, Serialize)]
pub struct BatchItemReport {
    /// Item name.
    pub name: String,
    /// `"baked"` or `"failed"`.
    pub status: &'static str,
    /// `mesh_bake_*` code of a failed item.
    pub code: Option<&'static str>,
    /// What failed.
    pub message: Option<String>,
    /// `"cpu"` or `"gpu"`.
    pub device: Option<String>,
    /// Texels on the low mesh.
    pub covered_texels: u32,
    /// Covered texels whose ray missed the high mesh.
    pub missed_texels: u32,
    /// `{range, measured}` of a height map, or null.
    pub height: Value,
    /// `{matched, unmatched_low, unmatched_high}`, or null when parts were not matched.
    pub parts: Value,
    /// Sidecar path relative to the output root.
    pub link: Option<String>,
    /// Map files.
    pub outputs: Vec<BatchOutput>,
}

/// One map file of a batch.
#[derive(Clone, Debug, Serialize)]
pub struct BatchOutput {
    /// Map name.
    pub kind: &'static str,
    /// Path relative to the output root, with `/`.
    pub path: String,
    /// BLAKE3 of the file, lowercase hex.
    pub blake3: String,
}

impl BatchReport {
    /// The report as a JSON value.
    #[must_use]
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Write the report as indented JSON.
    ///
    /// # Errors
    ///
    /// `mesh_bake_io`.
    pub fn write(&self, path: &Path) -> Result<(), BakeError> {
        let mut text = serde_json::to_string_pretty(self)
            .map_err(|e| BakeError::new(ERR_FAILED, format!("encode the report: {e}")))?;
        text.push('\n');
        write_atomic(path, text.as_bytes())
    }
}

/// Field list hashed by `cargo xtask check-formats` for [`BATCH_FORMAT`].
#[must_use]
pub fn batch_schema_fingerprint() -> String {
    let mut lines = vec![
        "meshbakebatch".to_string(),
        "syntax:json".to_string(),
        "format:string".to_string(),
        "version:u32".to_string(),
        "out_dir:string".to_string(),
        "defaults:settings?".to_string(),
        "items:(name:string,low_path:string,high_path:string,settings:settings?)*".to_string(),
        "unknown_field:reject".to_string(),
    ];
    lines.push(format!("settings:{}", SETTINGS.join(",")));
    lines.push("report:format,version,baked,failed,items".to_string());
    lines.push(
        "report_item:name,status,code,message,device,covered_texels,missed_texels,height,parts,link,outputs"
            .to_string(),
    );
    lines.push("report_output:kind,path,blake3".to_string());
    lines.join("\n")
}

/// No older manifest exists. Version 1 is the first version.
#[must_use]
pub fn batch_migration_sources() -> Vec<u32> {
    Vec::new()
}

fn bad(message: impl Into<String>) -> BakeError {
    BakeError::new(ERR_BAD_PARAMS, message)
}

/// Parse and check a manifest.
///
/// # Errors
///
/// `mesh_bake_bad_params` for a manifest that is not valid version 1 JSON, an unknown field or
/// setting, a repeated or unusable item name, or a path with `..`.
pub fn parse_batch_manifest(text: &str) -> Result<BatchManifest, BakeError> {
    if text.len() > MAX_BYTES {
        return Err(bad(format!("the manifest is larger than {MAX_BYTES} bytes")));
    }
    let manifest: BatchManifest = serde_json::from_str(text).map_err(|e| bad(format!("manifest: {e}")))?;
    if manifest.format != BATCH_FORMAT || manifest.version != BATCH_FORMAT_VERSION {
        return Err(bad(format!(
            "manifest {} version {} is not supported (this build reads {BATCH_FORMAT} version {BATCH_FORMAT_VERSION})",
            manifest.format, manifest.version
        )));
    }
    check_path(&manifest.out_dir)?;
    check_keys(&manifest.defaults, "defaults")?;
    if manifest.items.is_empty() || manifest.items.len() > MAX_ITEMS {
        return Err(bad(format!(
            "items has {} entries, outside 1..={MAX_ITEMS}",
            manifest.items.len()
        )));
    }
    let mut names = BTreeSet::new();
    for item in &manifest.items {
        let name = &item.name;
        let usable = !name.is_empty()
            && !name.starts_with('.')
            && !name.ends_with('.')
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
        if !usable {
            return Err(bad(format!("item name {name:?} is not a plain directory name")));
        }
        // Names that differ only in case are one directory on Windows and macOS.
        if !names.insert(name.to_ascii_lowercase()) {
            return Err(bad(format!("item name {name} is repeated")));
        }
        check_path(&item.low_path)?;
        check_path(&item.high_path)?;
        check_keys(&item.settings, name)?;
    }
    Ok(manifest)
}

fn check_keys(settings: &Map<String, Value>, place: &str) -> Result<(), BakeError> {
    match settings.keys().find(|k| !SETTINGS.contains(&k.as_str())) {
        Some(key) => Err(bad(format!("{place}: unknown setting {key}"))),
        None => Ok(()),
    }
}

/// Bake every item. Relative paths start at `base`.
///
/// `control` counts texels over the whole batch. A failed item is reported and the next one runs.
///
/// # Errors
///
/// `mesh_bake_cancelled` when the cancel flag is set. Finished items keep their files.
pub fn run_batch(
    manifest: &BatchManifest,
    base: &Path,
    control: Option<&BakeControl>,
) -> Result<BatchReport, BakeError> {
    let root = base.join(&manifest.out_dir);
    let settings: Vec<Value> = manifest
        .items
        .iter()
        .map(|item| {
            let mut merged = manifest.defaults.clone();
            merged.extend(item.settings.clone());
            Value::Object(merged)
        })
        .collect();
    let texels: Vec<u32> = settings.iter().map(texels).collect();
    if let Some(c) = control {
        c.done.store(0, Ordering::Relaxed);
        let total = texels.iter().fold(0u32, |sum, t| sum.saturating_add(*t));
        c.total.store(total, Ordering::Relaxed);
    }
    let mut report = BatchReport {
        format: BATCH_FORMAT,
        version: BATCH_FORMAT_VERSION,
        baked: 0,
        failed: 0,
        items: Vec::with_capacity(manifest.items.len()),
    };
    let mut before = 0u32;
    for ((item, settings), texels) in manifest.items.iter().zip(&settings).zip(texels) {
        let step = control.map(|c| item_control(c, before));
        let entry = match bake_item(item, settings, base, &root, step.as_ref()) {
            Ok(entry) => {
                report.baked += 1;
                entry
            }
            Err(e) if e.code == ERR_CANCELLED => return Err(e),
            Err(e) => {
                report.failed += 1;
                BatchItemReport {
                    name: item.name.clone(),
                    status: "failed",
                    code: Some(e.code),
                    message: Some(e.message),
                    device: None,
                    covered_texels: 0,
                    missed_texels: 0,
                    height: Value::Null,
                    parts: Value::Null,
                    link: None,
                    outputs: Vec::new(),
                }
            }
        };
        report.items.push(entry);
        before = before.saturating_add(texels);
        if let Some(c) = control {
            c.done.store(before, Ordering::Relaxed);
        }
    }
    Ok(report)
}

/// Texels of one item for the progress total. A bad resolution counts as none; the item fails.
fn texels(settings: &Value) -> u32 {
    let resolution = match settings.get("resolution") {
        None | Some(Value::Null) => 64,
        Some(v) => v.as_u64().unwrap_or(0),
    };
    if resolution > u64::from(MAX_RESOLUTION) {
        return 0;
    }
    (resolution * resolution) as u32
}

/// Control of one item that adds its texels to the batch counter.
fn item_control(batch: &BakeControl, before: u32) -> BakeControl {
    let control = BakeControl::from_shared(
        batch.cancel.clone(),
        Arc::new(AtomicU32::new(0)),
        Arc::new(AtomicU32::new(0)),
    );
    let done = batch.done.clone();
    control.set_step(move |texels| {
        done.fetch_max(before.saturating_add(texels), Ordering::Relaxed);
    });
    control
}

fn bake_item(
    item: &BatchItem,
    settings: &Value,
    base: &Path,
    root: &Path,
    control: Option<&BakeControl>,
) -> Result<BatchItemReport, BakeError> {
    if control.is_some_and(|c| c.cancel.load(Ordering::Relaxed)) {
        return Err(BakeError::new(
            ERR_CANCELLED,
            format!("stopped before item {}", item.name),
        ));
    }
    let low = read_mesh(base, &item.low_path)?;
    let high = read_mesh(base, &item.high_path)?;
    let (settings, gpu) = settings_from_json(settings, &low, base, MAX_RESOLUTION)?;
    let target = BakeTarget {
        dir: &root.join(&item.name),
        mesh_path: &item.low_path,
        high_path: &item.high_path,
    };
    let (output, written) = with_device(gpu, |device| {
        bake_to_dir(&low, &high, &settings, control, device, &target)
    })?;
    let relative = |path: &Path| {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        format!("{}/{file}", item.name)
    };
    Ok(BatchItemReport {
        name: item.name.clone(),
        status: "baked",
        code: None,
        message: None,
        covered_texels: output.covered_texels,
        missed_texels: output.missed_texels,
        height: height_json(&output),
        parts: parts_json(&output),
        link: Some(relative(&written.link_path)),
        outputs: written
            .textures
            .iter()
            .zip(&written.hashes)
            .map(|((kind, path), hash)| BatchOutput {
                kind: kind.as_str(),
                path: relative(path),
                blake3: hash.clone(),
            })
            .collect(),
        device: Some(output.device),
    })
}
