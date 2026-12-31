// SPDX-License-Identifier: MPL-2.0
//! `editor.font_subset` (ADR-16755): a subset of a project font for a list of code points, with the subsetter of
//! `regia assets font-subset --codepoints` (`regia_asset_pipeline::font_subset`).

use std::path::Path;

use regia_agent::protocol::RpcError;
use regia_agent::req_path::{project_file_in, project_path_in, read_file_capped};
use regia_agent::schema::ParamSchema;
use regia_asset_pipeline::font_subset::{
    UNREADABLE_KEPT, is_font_extension, parse_codepoints, plan_codepoints, run_plan, subset_font_with,
};
use regia_core::project_path::canonicalize_plain;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::data_panels::{PanelError, opt_bool, str_param};

const HINT: &str = "see book/agents/font-subset.md";

/// The largest font file read. The largest CJK collections are about half of this.
const MAX_FONT_BYTES: u64 = 256 << 20;

/// Parameter schema of `editor.font_subset`.
pub const FONT_SUBSET_PARAMS: &[ParamSchema] = &[
    ParamSchema {
        name: "font",
        kind: "string",
        required: true,
        description: "Project-relative font file (.ttf, .otf, .ttc, .otc). It is never written.",
    },
    ParamSchema {
        name: "codepoints",
        kind: "string",
        required: true,
        description: "Hexadecimal code points and inclusive ranges, separated by commas or spaces: \
            \"U+4E00-4E10, 3042\". At most 65536 characters.",
    },
    ParamSchema {
        name: "out",
        kind: "string",
        required: false,
        description: "Project-relative font file to write. Without it nothing is written.",
    },
    ParamSchema {
        name: "overwrite",
        kind: "boolean",
        required: false,
        description: "Replace an existing `out` (default false).",
    },
];

fn refuse(code: &str, message: impl Into<String>) -> RpcError {
    PanelError::new(code, message).rpc(HINT)
}

/// True when `path` has one of the font file extensions.
fn has_font_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| is_font_extension(&ext.to_ascii_lowercase()))
}

/// `editor.font_subset`: reports what a subset for the listed characters keeps, and writes it when `out` is given. The
/// file can be made again from the same call, so it is not an undo step.
pub(super) fn font_subset_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("editor_font_subset").entered();
    let font = str_param(params, "font")?;
    let list = str_param(params, "codepoints")?;
    let overwrite = opt_bool(params, "overwrite")?.unwrap_or(false);
    let out = match params.get("out") {
        None | Some(Value::Null) => None,
        Some(_) => Some(str_param(params, "out")?),
    };
    let root = crate::mesh_source::project_root(world)
        .ok_or_else(|| refuse("font_subset_no_project", "no project is open"))?;
    let chars = parse_codepoints(list).map_err(|e| refuse(e.code(), e.to_string()))?;
    let source = project_file_in(&root, "font", font)?;
    let target = match out {
        Some(rel) => {
            let path = project_path_in(&root, "out", rel)?;
            if !has_font_extension(&path) {
                return Err(refuse(
                    "font_subset_bad_path",
                    format!("`out` must end in .ttf, .otf, .ttc or .otc: {rel}"),
                ));
            }
            if path.is_dir() {
                return Err(refuse(
                    "font_subset_bad_path",
                    format!("`out` is a folder: {rel}"),
                ));
            }
            // Resolved, so another spelling of the source, or a link to it, is the source too.
            if let (Ok(a), Ok(b)) = (canonicalize_plain(&path), canonicalize_plain(&source))
                && a == b
            {
                return Err(refuse(
                    "font_subset_bad_path",
                    format!("`out` is the source font: {rel}"),
                ));
            }
            // `symlink_metadata` also sees a link whose target is missing.
            if !overwrite && std::fs::symlink_metadata(&path).is_ok() {
                return Err(refuse(
                    "font_subset_exists",
                    format!("{rel} exists; pass `overwrite: true` to replace it"),
                ));
            }
            Some((rel, path))
        }
        None => None,
    };
    let bytes = read_file_capped(&source, MAX_FONT_BYTES)
        .map_err(|e| refuse("font_subset_read_failed", format!("{font}: {e}")))?;
    let plan = plan_codepoints(&chars, &bytes);
    let made = run_plan(font, &bytes, &plan);
    if made.summary.code.as_deref() == Some(UNREADABLE_KEPT) {
        return Err(match subset_font_with(&bytes, &chars, &plan.glyphs) {
            Err(e) => refuse(e.code(), format!("{font}: {e}")),
            Ok(_) => refuse(UNREADABLE_KEPT, made.warnings.join("; ")),
        });
    }
    let written = match target {
        Some((rel, path)) => {
            crate::atomic_write::write_atomic(&path, &made.bytes)
                .map_err(|e| refuse("font_subset_write_failed", e))?;
            Some(rel)
        }
        None => None,
    };
    Ok(json!({
        "font": made.summary,
        "written": written,
        "warnings": made.warnings,
    }))
}
