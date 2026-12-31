// SPDX-License-Identifier: MPL-2.0
//! Resolve mesh bake inputs and outputs before the host starts any file operations.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{bad, err, opt_str};
use crate::{protocol::RpcError, req_path};

/// Load the manifest once on the worker. The hook must see exactly the contents whose paths
/// were checked, even if the project replaces the file during the bake.
pub(super) fn prepare(root: &Path, params: &mut Value, batch: bool) -> Result<(), RpcError> {
    if !batch {
        if let Some(object) = params.as_object_mut() {
            object.remove("_mesh_high_label");
        }
        for key in ["low_path", "high_path", "cage_path", "out_dir", "link"] {
            if let Some(text) = opt_str(params, key)? {
                let path = resolve(root, root, key, text)?;
                if key == "high_path" {
                    // The sidecar stores the author's label, independent of the host directory.
                    params["_mesh_high_label"] = Value::String(text.into());
                }
                params[key] = path_value(&path)?;
            }
        }
        if let Some(skew) = params.get_mut("skew")
            && let Some(text) = opt_str(skew, "map_path")?
        {
            skew["map_path"] = path_value(&resolve(root, root, "skew.map_path", text)?)?;
        }
        return Ok(());
    }
    if let Some(text) = opt_str(params, "report_path")? {
        params["report_path"] = path_value(&resolve(root, root, "report_path", text)?)?;
    }
    let base = if let Some(text) = opt_str(params, "manifest_path")? {
        let path = resolve(root, root, "manifest_path", text)?;
        let bytes = req_path::read_file_capped(&path, 16 << 20)
            .map_err(|e| err("mesh_bake_io", format!("read {text}: {e}")))?;
        params["manifest"] = serde_json::from_slice(&bytes).map_err(|e| bad(format!("manifest: {e}")))?;
        params["manifest_path"] = Value::Null;
        path.parent().unwrap_or(root).to_owned()
    } else {
        root.to_owned()
    };
    // This base comes only from the resolved manifest location or the host project.
    params["_mesh_base"] = path_value(&base)?;
    let manifest = &params["manifest"];
    let out = opt_str(manifest, "out_dir")?.ok_or_else(|| bad("missing out_dir"))?;
    let output = resolve(root, &base, "out_dir", out)?;
    check_settings(root, &base, &manifest["defaults"])?;
    if let Some(items) = manifest["items"].as_array() {
        if items.len() > 4096 {
            return Err(bad("manifest exceeds 4096 items"));
        }
        for item in items {
            if let Some(name) = opt_str(item, "name")? {
                resolve(root, &output, "item.name", name)?;
            }
            for key in ["low_path", "high_path"] {
                if let Some(text) = opt_str(item, key)? {
                    resolve(root, &base, key, text)?;
                }
            }
            check_settings(root, &base, &item["settings"])?;
        }
    }
    Ok(())
}

fn check_settings(root: &Path, base: &Path, settings: &Value) -> Result<(), RpcError> {
    if let Some(text) = opt_str(settings, "cage_path")? {
        resolve(root, base, "cage_path", text)?;
    }
    if let Some(text) = opt_str(&settings["skew"], "map_path")? {
        resolve(root, base, "skew.map_path", text)?;
    }
    Ok(())
}

fn path_value(path: &Path) -> Result<Value, RpcError> {
    path.to_str()
        .map(|text| Value::String(text.into()))
        .ok_or_else(|| bad("path is not UTF-8"))
}

fn resolve(root: &Path, base: &Path, key: &str, text: &str) -> Result<PathBuf, RpcError> {
    super::check_path(text)?;
    let path = if Path::new(text).is_absolute() {
        PathBuf::from(text)
    } else {
        regia_core::project_path::check_relative(text).map_err(|e| bad(format!("{key}: {e}")))?;
        base.join(text)
    };
    let raw = path.to_str().ok_or_else(|| bad("path is not UTF-8"))?;
    req_path::document_path_in(root, key, raw).map_err(|error| bad(error.message))
}
