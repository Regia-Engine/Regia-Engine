// SPDX-License-Identifier: MPL-2.0
//! Agent methods for hair grooms (`book/agents/hair-groom.md`, ADR-15803):
//!
//! - `hair.groom_import`: imports guide curves from a project-relative `.glb` / `.gltf` file
//!   (glTF line primitives or `guides_*` / `guide_*` / `groom_*` line-strip nodes with optional
//!   skinned mesh root binding) and writes a validated `.groom.ron` v1 file atomically (or runs
//!   in memory when `dry_run: true`). Runs through [`GroomImportHook`], which desktop hosts
//!   linking `regia_asset_pipeline` install (the editor installs
//!   `regia_asset_pipeline::guide_curves::agent_groom_import`).
//! - `hair.groom_get`: reads and validates a project-relative `.groom.ron` v1 file and returns
//!   its summary metrics, interpolation settings, shading parameters, and optional per-guide
//!   details. Available in every build without needing the desktop pipeline.

use std::path::Path;

use regia_app::prelude::*;
use regia_asset::groom::{GROOM_SUFFIX, GroomAsset, MAX_POINT_WIDTH_M, MAX_STRANDS_PER_GUIDE};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

/// Host callback implementing the desktop glTF guide-curve import half of `hair.groom_import`:
/// `(project_root, normalized_params) -> summary JSON or (error_code, message)`.
pub type GroomImportFn = fn(&Path, &Value) -> Result<Value, (&'static str, String)>;

/// Resource installed by hosts that link `regia_asset_pipeline` so `hair.groom_import` can read
/// glTF/GLB guide curves while keeping `regia_agent` runtime-safe.
#[derive(Resource, Clone, Copy)]
pub struct GroomImportHook(pub GroomImportFn);

/// Error code: no groom importer hook is installed in this build.
pub const IMPORTER_UNAVAILABLE: &str = "groom_importer_unavailable";

/// Error code: `source` is not `.glb`/`.gltf` or `output`/`path` is not `.groom.ron`.
pub const WRONG_EXTENSION: &str = "groom_wrong_extension";

/// Default maximum guides returned when `include_guides` is `true` on `hair.groom_get`.
const DEFAULT_MAX_GUIDES: usize = 64;

/// Hard cap on `max_guides` returned inline by `hair.groom_get`.
const HARD_MAX_GUIDES: usize = 4096;

const HINT: &str = "see book/agents/hair-groom.md";

fn proto_error(code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(protocol::INVALID_PARAMS, code, message, hint)
}

fn check_f64_range(params: &Value, field: &str, lo: f64, hi: f64) -> Result<(), RpcError> {
    let Some(val) = params.get(field) else {
        return Ok(());
    };
    let ok = val
        .as_f64()
        .is_some_and(|n| n.is_finite() && (lo..=hi).contains(&n));
    if !ok {
        return Err(RpcError::invalid_params(format!(
            "`{field}` must be a finite number in {lo}..={hi}"
        )));
    }
    Ok(())
}

fn check_rgb(params: &Value, field: &str) -> Result<(), RpcError> {
    let Some(val) = params.get(field) else {
        return Ok(());
    };
    let ok = val.as_array().is_some_and(|a| {
        a.len() == 3
            && a.iter().all(|x| {
                x.as_f64()
                    .is_some_and(|n| n.is_finite() && (0.0..=4.0).contains(&n))
            })
    });
    if !ok {
        return Err(RpcError::invalid_params(format!(
            "`{field}` must be [r, g, b], linear, each finite in 0..=4"
        )));
    }
    Ok(())
}

fn default_output_for(source: &str) -> String {
    let lower = source.to_ascii_lowercase();
    let stem = if lower.ends_with(".glb") {
        &source[..source.len() - 4]
    } else if lower.ends_with(".gltf") {
        &source[..source.len() - 5]
    } else {
        source
    };
    format!("{stem}{GROOM_SUFFIX}")
}

/// `hair.groom_import { source, output?, binding_mesh?, name?, group?, forward?, scale?, ... }`.
///
/// # Errors
/// Returns `F0002` for invalid parameters or out-of-project paths, [`WRONG_EXTENSION`],
/// [`IMPORTER_UNAVAILABLE`], or the importer's `groom_*` error codes.
pub fn groom_import(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let source = match params.get("source") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().replace('\\', "/"),
        _ => {
            return Err(RpcError::invalid_params(
                "`source` (a project-relative .glb or .gltf file) is required",
            ));
        }
    };
    let root = crate::req_path::project_root(world);
    crate::req_path::project_path_in(&root, "source", &source)?;
    let lower_source = source.to_ascii_lowercase();
    if !(lower_source.ends_with(".glb") || lower_source.ends_with(".gltf")) {
        return Err(proto_error(
            WRONG_EXTENSION,
            format!("`{source}` is not a .glb or .gltf file"),
            "pass a glTF 2.0 guide-curve source such as assets/hair/hero.glb",
        ));
    }

    let output = match params.get("output") {
        None | Some(Value::Null) => default_output_for(&source),
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().replace('\\', "/"),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`output` must be a non-empty project-relative .groom.ron path",
            ));
        }
    };
    crate::req_path::project_path_in(&root, "output", &output)?;
    if !output.to_ascii_lowercase().ends_with(GROOM_SUFFIX) || output.len() <= GROOM_SUFFIX.len() {
        return Err(proto_error(
            WRONG_EXTENSION,
            format!("`{output}` must end with {GROOM_SUFFIX}"),
            "pass an output path such as assets/hair/hero.groom.ron",
        ));
    }

    if let Some(bm) = params.get("binding_mesh") {
        match bm {
            Value::Null => {}
            Value::String(s) if !s.trim().is_empty() => {
                let norm = s.trim().replace('\\', "/");
                crate::req_path::project_path_in(&root, "binding_mesh", &norm)?;
            }
            _ => {
                return Err(RpcError::invalid_params(
                    "`binding_mesh` must be a non-empty project-relative path",
                ));
            }
        }
    }

    if let Some(fwd) = params.get("forward")
        && !matches!(fwd.as_str(), Some("convert" | "keep"))
    {
        return Err(RpcError::invalid_params(
            "`forward` must be \"convert\" or \"keep\"",
        ));
    }
    if let Some(scale) = params.get("scale")
        && !scale.as_f64().is_some_and(|v| v.is_finite() && v > 0.0)
    {
        return Err(RpcError::invalid_params("`scale` must be a finite number > 0"));
    }
    check_f64_range(params, "root_width_m", 1e-6, f64::from(MAX_POINT_WIDTH_M))?;
    check_f64_range(params, "tip_width_m", 1e-6, f64::from(MAX_POINT_WIDTH_M))?;
    if let Some(spg) = params.get("strands_per_guide")
        && !spg
            .as_u64()
            .is_some_and(|n| (1..=u64::from(MAX_STRANDS_PER_GUIDE)).contains(&n))
    {
        return Err(RpcError::invalid_params(format!(
            "`strands_per_guide` must be an integer in 1..={MAX_STRANDS_PER_GUIDE}"
        )));
    }
    if let Some(seed) = params.get("seed")
        && seed.as_u64().is_none()
    {
        return Err(RpcError::invalid_params("`seed` must be a non-negative integer"));
    }
    check_f64_range(params, "clumping", 0.0, 1.0)?;
    check_f64_range(params, "root_radius_m", 0.0, 1.0)?;
    check_f64_range(params, "melanin", 0.0, 1.0)?;
    check_f64_range(params, "red_melanin", 0.0, 1.0)?;
    check_f64_range(params, "roughness", 0.01, 1.0)?;
    check_f64_range(params, "azimuthal_roughness", 0.01, 1.0)?;
    check_f64_range(params, "cuticle_tilt", -0.5, 0.5)?;
    check_f64_range(params, "per_strand_variation", 0.0, 1.0)?;
    check_rgb(params, "root_color")?;
    check_rgb(params, "tip_color")?;
    if let Some(dry) = params.get("dry_run")
        && !dry.is_boolean()
    {
        return Err(RpcError::invalid_params("`dry_run` must be a boolean"));
    }

    let Some(hook) = world.get_resource::<GroomImportHook>().copied() else {
        return Err(proto_error(
            IMPORTER_UNAVAILABLE,
            "the glTF guide-curve importer is not installed in this build",
            "run in the editor or a host that installs regia_agent::groom::GroomImportHook",
        ));
    };

    let mut normalized = params.clone();
    if let Some(obj) = normalized.as_object_mut() {
        obj.insert("source".into(), json!(source));
        obj.insert("output".into(), json!(output));
        if let Some(bm) = crate::params::opt_str(params, "binding_mesh")?.map(|s| s.trim().replace('\\', "/"))
        {
            obj.insert("binding_mesh".into(), json!(bm));
        }
    }

    (hook.0)(&root, &normalized).map_err(|(code, message)| proto_error(code, message, HINT))
}

pub(crate) fn read_groom(world: &World, path: &str) -> Result<GroomAsset, RpcError> {
    let root = crate::req_path::project_root(world);
    let disk_path = crate::req_path::project_path_in(&root, "path", path)?;
    if !path.to_ascii_lowercase().ends_with(GROOM_SUFFIX) || path.len() <= GROOM_SUFFIX.len() {
        return Err(proto_error(
            WRONG_EXTENSION,
            format!("`{path}` is not a {GROOM_SUFFIX} file"),
            "pass a groom file such as assets/hair/hero.groom.ron",
        ));
    }

    let meta = std::fs::metadata(&disk_path).map_err(|e| {
        proto_error(
            "groom_io",
            format!("cannot read `{path}`: {e}"),
            "check that the .groom.ron file exists inside the project",
        )
    })?;
    if !meta.is_file() {
        return Err(proto_error(
            "groom_io",
            format!("`{path}` is not a regular file"),
            "pass a regular .groom.ron file inside the project",
        ));
    }
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(&disk_path)
        .and_then(|file| {
            file.take(regia_asset::groom::MAX_GROOM_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(|e| {
            proto_error(
                "groom_io",
                format!("cannot read `{path}`: {e}"),
                "check that the .groom.ron file exists inside the project",
            )
        })?;
    GroomAsset::from_ron_bytes(&bytes).map_err(|e| proto_error(e.code(), e.to_string(), HINT))
}

/// `hair.groom_get { path, include_guides?, max_guides? }`.
///
/// # Errors
/// Returns `F0002` for missing/invalid params or escaping paths, [`WRONG_EXTENSION`], `groom_io`,
/// or [`regia_asset::groom::GroomError`] codes (`groom_parse`, `groom_version`, `groom_bad_path`,
/// `groom_invalid`).
pub fn groom_get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = match params.get("path") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().replace('\\', "/"),
        _ => {
            return Err(RpcError::invalid_params(
                "`path` (a project-relative .groom.ron file) is required",
            ));
        }
    };
    let include_guides = match params.get("include_guides") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(RpcError::invalid_params("`include_guides` must be a boolean")),
    };
    let max_guides = match params.get("max_guides") {
        None | Some(Value::Null) => DEFAULT_MAX_GUIDES,
        Some(v) => match v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|&n| n <= HARD_MAX_GUIDES)
        {
            Some(n) => n,
            None => {
                return Err(RpcError::invalid_params(format!(
                    "`max_guides` must be an integer in 0..={HARD_MAX_GUIDES}"
                )));
            }
        },
    };

    let groom = read_groom(world, &path)?;
    let summary = groom.summary();

    let mut out = json!({
        "path": path,
        "format_version": summary.format_version,
        "name": summary.name,
        "binding_mesh": summary.binding_mesh,
        "guide_count": summary.guide_count,
        "total_points": summary.total_points,
        "bound_guide_count": summary.bound_guide_count,
        "total_strands": summary.total_strands,
        "min_length_m": summary.min_length_m,
        "max_length_m": summary.max_length_m,
        "mean_length_m": summary.mean_length_m,
        "min_width_m": summary.min_width_m,
        "max_width_m": summary.max_width_m,
        "groups": summary.groups,
        "bounds_min": summary.bounds_min,
        "bounds_max": summary.bounds_max,
        "interpolation": groom.interpolation,
        "shading": groom.shading,
    });

    if include_guides {
        let guides: Vec<Value> = groom
            .guides
            .iter()
            .take(max_guides)
            .enumerate()
            .map(|(index, g)| {
                json!({
                    "index": index,
                    "group": g.group,
                    "point_count": g.points.len(),
                    "arc_length_m": g.arc_length(),
                    "root": g.points.first(),
                    "tip": g.points.last(),
                    "root_width_m": g.widths.first(),
                    "tip_width_m": g.widths.last(),
                    "root_binding": g.root_binding,
                })
            })
            .collect();
        out["guides"] = Value::Array(guides);
        out["guides_truncated"] = json!(groom.guides.len() > max_guides);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(e: &RpcError) -> Option<&str> {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
    }

    #[test]
    fn groom_import_validates_paths_extensions_and_hook() {
        let mut world = World::new();
        assert_eq!(
            groom_import(&mut world, &json!({}))
                .expect_err("missing source")
                .code,
            protocol::INVALID_PARAMS
        );
        let esc = groom_import(&mut world, &json!({ "source": "../escape.glb" })).expect_err("escape");
        assert_eq!(code(&esc), Some("F0002"));
        let ext = groom_import(&mut world, &json!({ "source": "assets/hair.png" })).expect_err("png");
        assert_eq!(code(&ext), Some(WRONG_EXTENSION));
        let out_ext = groom_import(
            &mut world,
            &json!({ "source": "assets/hair.glb", "output": "assets/hair.ron" }),
        )
        .expect_err("bad output ext");
        assert_eq!(code(&out_ext), Some(WRONG_EXTENSION));
        let unavail = groom_import(&mut world, &json!({ "source": "assets/hair.glb" })).expect_err("no hook");
        assert_eq!(code(&unavail), Some(IMPORTER_UNAVAILABLE));
    }

    #[test]
    fn groom_get_validates_extension_and_reads_missing_file_as_groom_io() {
        let mut world = World::new();
        let bad_ext = groom_get(&mut world, &json!({ "path": "assets/hair.ron" })).expect_err("ext");
        assert_eq!(code(&bad_ext), Some(WRONG_EXTENSION));
        let missing =
            groom_get(&mut world, &json!({ "path": "assets/does_not_exist.groom.ron" })).expect_err("io");
        assert_eq!(code(&missing), Some("groom_io"));
    }
}
