// SPDX-License-Identifier: MPL-2.0
//! Named render layers (P-132, ADR-13580): the project's names for the 32 bits of a render layer
//! mask (`Camera::layer_mask`, `LightLayers::mask`, any field with `@LayerMask("render")`), kept in
//! `config/render_layers.ron` so a team shares them through revision control.
//!
//! The file is the frozen format `render-layers`, version 1 ([`RENDER_LAYERS_FORMAT_VERSION`]):
//!
//! ```ron
//! (
//!     format_version: 1,
//!     layers: [
//!         (bit: 0, name: "World"),
//!         (bit: 3, name: "Interior"),
//!     ],
//! )
//! ```
//!
//! A bit without a row is `Layer <bit>`. A row with a bit past 31, a blank or too long name, or a
//! bit or name an earlier row already has is not shown and is written back unchanged. A file from
//! a newer editor, or one that does not parse, is reported and never written; its bits show
//! numbered. The Inspector's bit-layer grid reads the names through a cache keyed by the file's
//! modification time, so drawing it reads no file while the file is unchanged.
//!
//! The names are edited in **Project settings ▸ Render layers** and by `editor.render_layers_get`
//! and `editor.render_layers_edit` (`book/agents/render-layers.md`). Only the editor reads the
//! file: masks in scenes stay plain numbers, so renaming a layer rewrites nothing else.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::SystemTime;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::viewport_agent::Handler;

/// The current version of `config/render_layers.ron`.
pub const RENDER_LAYERS_FORMAT_VERSION: u32 = 1;

/// The file, relative to the project root.
pub const RENDER_LAYERS_FILE: &str = "config/render_layers.ron";

/// The bits a render layer mask has (`u32` masks).
pub const RENDER_LAYER_COUNT: u32 = 32;

/// The longest name a render layer may have, in characters.
pub const MAX_NAME_CHARS: usize = 32;

/// One named bit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderLayerName {
    /// The bit, 0 to 31.
    pub bit: u32,
    /// The name shown for the bit.
    pub name: String,
}

/// Version 1 of the file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct RenderLayersFileV1 {
    #[serde(default = "crate::editor_prefs::version_missing")]
    format_version: u32,
    #[serde(default)]
    layers: Vec<RenderLayerName>,
}

/// The serde shape of the file (field lists of every struct), for format checks.
#[must_use]
pub fn render_layers_schema_fingerprint() -> String {
    regia_core::schema::join_field_lists(&[
        regia_core::schema::serde_field_names::<RenderLayersFileV1>(),
        regia_core::schema::serde_field_names::<RenderLayerName>(),
    ])
}

/// The `from` versions of the registered migration steps (none: version 1 is the first).
#[must_use]
pub fn render_layers_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// Why reading or editing the names failed. [`Self::code`] is the protocol code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderLayersError {
    /// An edit names a bit past 31 or a name that is not valid or is taken.
    BadEdit(String),
    /// No project is open.
    NoProject,
    /// The file was written by a newer editor and is kept read-only.
    ReadOnly(String),
    /// The file does not parse.
    Parse(String),
    /// Reading or writing failed.
    Io(String),
}

impl RenderLayersError {
    /// The protocol code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadEdit(_) => "render_layers_bad_edit",
            Self::NoProject => "no_project",
            Self::ReadOnly(_) => "render_layers_read_only",
            Self::Parse(_) => "render_layers_parse",
            Self::Io(_) => "render_layers_io",
        }
    }
}

impl std::fmt::Display for RenderLayersError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoProject => f.write_str("no project is open"),
            Self::BadEdit(why) | Self::ReadOnly(why) | Self::Parse(why) | Self::Io(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for RenderLayersError {}

/// What the file holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderLayersRead {
    /// The named bits, in bit order.
    pub layers: Vec<RenderLayerName>,
    /// Rows not shown (a bit past 31, a name that is not valid, a repeated bit or name), kept to
    /// be written back unchanged so no save loses them.
    pub kept: Vec<RenderLayerName>,
}

impl RenderLayersRead {
    /// The name of every bit, `Layer <bit>` for a bit without one.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        (0..RENDER_LAYER_COUNT)
            .map(|bit| {
                self.layers
                    .iter()
                    .find(|l| l.bit == bit)
                    .map_or_else(|| numbered(bit), |l| l.name.clone())
            })
            .collect()
    }
}

/// `Layer <bit>`.
fn numbered(bit: u32) -> String {
    format!("Layer {bit}")
}

/// Whether `name` can name a layer: 1 to [`MAX_NAME_CHARS`] characters without surrounding spaces.
#[must_use]
pub fn valid_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty() && trimmed.chars().count() <= MAX_NAME_CHARS && trimmed == name
}

/// Reads file text of any supported version.
///
/// # Errors
///
/// [`RenderLayersError::Parse`], or [`RenderLayersError::ReadOnly`] for a newer version.
pub fn parse(text: &str) -> Result<RenderLayersRead, RenderLayersError> {
    let file =
        crate::editor_prefs::read_versioned(text, RENDER_LAYERS_FORMAT_VERSION, |f: &RenderLayersFileV1| {
            f.format_version
        })
        .map_err(|e| match e {
            crate::editor_prefs::VersionedError::Parse(m) => RenderLayersError::Parse(m),
            crate::editor_prefs::VersionedError::Newer(found) => RenderLayersError::ReadOnly(format!(
                "written by a newer editor (format_version {found}, this editor reads up to \
             {RENDER_LAYERS_FORMAT_VERSION}); left untouched"
            )),
        })?;
    let mut layers: Vec<RenderLayerName> = Vec::with_capacity(file.layers.len());
    let mut kept = Vec::new();
    for row in file.layers {
        let shown = row.bit < RENDER_LAYER_COUNT
            && valid_name(&row.name)
            && !layers.iter().any(|l| l.bit == row.bit || l.name == row.name);
        if shown {
            layers.push(row);
        } else {
            kept.push(row);
        }
    }
    layers.sort_by_key(|l| l.bit);
    Ok(RenderLayersRead { layers, kept })
}

/// The file text of `read`, current version: the named bits in bit order, then the kept rows.
#[must_use]
pub fn to_text(read: &RenderLayersRead) -> String {
    let file = RenderLayersFileV1 {
        format_version: RENDER_LAYERS_FORMAT_VERSION,
        layers: read.layers.iter().chain(&read.kept).cloned().collect(),
    };
    ron::ser::to_string_pretty(&file, regia_core::ron_pretty())
        .unwrap_or_else(|_| format!("(format_version: {RENDER_LAYERS_FORMAT_VERSION}, layers: [])"))
}

/// `<root>/config/render_layers.ron`.
#[must_use]
pub fn config_path(root: &Path) -> PathBuf {
    root.join(RENDER_LAYERS_FILE)
}

/// The project's names (`None`: no file).
///
/// # Errors
///
/// The file cannot be read, does not parse, or is from a newer editor.
pub fn load(root: &Path) -> Result<Option<RenderLayersRead>, RenderLayersError> {
    let path = config_path(root);
    match std::fs::read_to_string(&path) {
        Ok(text) => parse(&text).map(Some).map_err(|e| prefixed(&path, e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(RenderLayersError::Io(format!("{}: {e}", path.display()))),
    }
}

/// `e` with the file's path in front of its message.
fn prefixed(path: &Path, e: RenderLayersError) -> RenderLayersError {
    let at = |why: String| format!("{}: {why}", path.display());
    match e {
        RenderLayersError::Parse(why) => RenderLayersError::Parse(at(why)),
        RenderLayersError::ReadOnly(why) => RenderLayersError::ReadOnly(at(why)),
        other => other,
    }
}

/// `read` with `edits` applied in order: a name sets the bit's name, an empty name removes it.
///
/// # Errors
///
/// [`RenderLayersError::BadEdit`] for a bit past 31, a name that is not valid, or a name another
/// bit has after the earlier edits.
pub fn apply_edits(
    read: &RenderLayersRead,
    edits: &[RenderLayerName],
) -> Result<RenderLayersRead, RenderLayersError> {
    let mut out = read.clone();
    for edit in edits {
        if edit.bit >= RENDER_LAYER_COUNT {
            return Err(RenderLayersError::BadEdit(format!(
                "bit {} is past the last render layer ({})",
                edit.bit,
                RENDER_LAYER_COUNT - 1
            )));
        }
        out.layers.retain(|l| l.bit != edit.bit);
        if edit.name.is_empty() {
            continue;
        }
        if !valid_name(&edit.name) {
            return Err(RenderLayersError::BadEdit(format!(
                "`{}`: a render layer name has 1 to {MAX_NAME_CHARS} characters and no surrounding spaces",
                edit.name
            )));
        }
        if let Some(other) = out.layers.iter().find(|l| l.name == edit.name) {
            return Err(RenderLayersError::BadEdit(format!(
                "`{}` already names bit {}",
                edit.name, other.bit
            )));
        }
        out.layers.push(edit.clone());
    }
    out.layers.sort_by_key(|l| l.bit);
    Ok(out)
}

/// Applies `edits` to the project's file (created when missing), all or nothing, and returns what
/// the file then holds.
///
/// # Errors
///
/// [`RenderLayersError::BadEdit`], or the file cannot be read, parsed, or written (a file from a
/// newer editor is never written).
pub fn edit(root: &Path, edits: &[RenderLayerName]) -> Result<RenderLayersRead, RenderLayersError> {
    let read = load(root)?.unwrap_or_default();
    let next = apply_edits(&read, edits)?;
    if next != read || !config_path(root).exists() {
        let path = config_path(root);
        crate::atomic_write::write_atomic(&path, to_text(&next).as_bytes()).map_err(RenderLayersError::Io)?;
        forget(&path);
    }
    Ok(next)
}

/// The cached read of one file: its modification time when read, the names, and why the file was
/// not used.
struct Cached {
    modified: Option<SystemTime>,
    read: RenderLayersRead,
    error: Option<String>,
}

/// Project roots kept at once (a test run opens many temporary projects).
const MAX_CACHED: usize = 16;

fn cache() -> &'static Mutex<HashMap<PathBuf, Cached>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, Cached>>> = OnceLock::new();
    CACHE.get_or_init(Mutex::default)
}

/// Drops the cached read of `path` (after the editor writes it, a write within the file system's
/// time resolution keeps its modification time).
fn forget(path: &Path) {
    cache()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(path);
}

/// The project's names and why the file was not used (`None`: it was, or there is none), read
/// again only when the file's modification time changes.
#[must_use]
pub fn cached(root: &Path) -> (RenderLayersRead, Option<String>) {
    let path = config_path(root);
    let modified = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
    let mut cache = cache().lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(hit) = cache.get(&path)
        && hit.modified == modified
    {
        return (hit.read.clone(), hit.error.clone());
    }
    let _span = tracing::info_span!(target: "regia_editor", "render_layers_read").entered();
    let (read, error) = match load(root) {
        Ok(read) => (read.unwrap_or_default(), None),
        Err(e) => (RenderLayersRead::default(), Some(e.to_string())),
    };
    if cache.len() >= MAX_CACHED && !cache.contains_key(&path) {
        cache.clear();
    }
    cache.insert(
        path,
        Cached {
            modified,
            read: read.clone(),
            error: error.clone(),
        },
    );
    (read, error)
}

/// The name of every render layer bit in the project at `root` (`Layer <bit>` for an unnamed bit,
/// every bit numbered without a project or a usable file).
#[must_use]
pub fn layer_names(root: Option<&Path>) -> Vec<String> {
    match root {
        Some(root) => cached(root).0.names(),
        None => RenderLayersRead::default().names(),
    }
}

/// The agent's view of the names.
#[must_use]
pub fn layers_json(root: &Path) -> Value {
    let (read, error) = cached(root);
    let layers: Vec<Value> = (0..RENDER_LAYER_COUNT)
        .map(|bit| {
            let named = read.layers.iter().find(|l| l.bit == bit);
            json!({
                "bit": bit,
                "name": named.map_or_else(|| numbered(bit), |l| l.name.clone()),
                "named": named.is_some(),
            })
        })
        .collect();
    let mut out = json!({
        "path": RENDER_LAYERS_FILE,
        "exists": config_path(root).exists(),
        "count": RENDER_LAYER_COUNT,
        "layers": layers,
        "kept": read.kept.len(),
    });
    if let Some(error) = error {
        out["error"] = Value::String(error);
    }
    out
}

/// The text boxes of the section (kept in egui memory between frames).
#[derive(Clone, Debug, Default)]
struct Draft {
    /// The text of each bit's box.
    boxes: Vec<String>,
    /// The names the boxes were filled from: when the file changes under them, they refill.
    seeds: Vec<String>,
    /// The last edit's error.
    toast: String,
}

/// The Project Settings section: one text box per bit. Enter, or leaving the box, saves it through
/// [`edit`] (an empty box removes the name).
pub fn section(ui: &mut egui::Ui, root: &Path) {
    let id = ui.make_persistent_id("render_layers_draft");
    let mut draft: Draft = ui.data_mut(|d| d.get_temp(id)).unwrap_or_default();
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let (read, error) = cached(root);
    if let Some(error) = &error {
        ui.colored_label(tokens.error, error);
    } else if !config_path(root).exists() {
        ui.weak(tr!(
            "ed-render-layers-no-file-yet",
            "No config/render_layers.ron yet: every bit is numbered; the first name writes the file."
        ));
    }
    let seeds: Vec<String> = (0..RENDER_LAYER_COUNT)
        .map(|bit| {
            read.layers
                .iter()
                .find(|l| l.bit == bit)
                .map(|l| l.name.clone())
                .unwrap_or_default()
        })
        .collect();
    if draft.seeds != seeds {
        draft.boxes.clone_from(&seeds);
        draft.seeds = seeds;
    }
    let mut commit: Option<RenderLayerName> = None;
    ui.add_enabled_ui(error.is_none(), |ui| {
        egui::Grid::new(id.with("grid")).num_columns(2).show(ui, |ui| {
            for (bit, text) in (0..RENDER_LAYER_COUNT).zip(draft.boxes.iter_mut()) {
                ui.label(tr!("ed-render-layers-bit", "Bit { $bit }", bit = bit));
                let response = ui.add(
                    crate::controls::floor_singleline(ui, text)
                        .hint_text(numbered(bit))
                        .desired_width(160.0),
                );
                let seed = draft.seeds.get(bit as usize).map(String::as_str);
                if response.lost_focus() && seed != Some(text.trim()) {
                    commit = Some(RenderLayerName {
                        bit,
                        name: text.trim().to_owned(),
                    });
                }
                ui.end_row();
            }
        });
    });
    if let Some(change) = commit {
        match edit(root, &[change]) {
            Ok(_) => draft.toast.clear(),
            Err(e) => {
                draft.toast = e.to_string();
                // The box goes back to the file's name.
                draft.seeds.clear();
            }
        }
    }
    if !draft.toast.is_empty() {
        ui.colored_label(tokens.error, &draft.toast);
    }
    ui.data_mut(|d| d.insert_temp(id, draft));
}

fn rpc(e: &RenderLayersError) -> RpcError {
    let hint = match e {
        RenderLayersError::NoProject => "open one with editor.open_project",
        RenderLayersError::BadEdit(_) => "nothing was written; see editor.render_layers_get",
        _ => "nothing was written; fix or remove config/render_layers.ron",
    };
    RpcError::new(INVALID_PARAMS, e.code(), e.to_string(), hint)
}

fn project_root(world: &World) -> Result<PathBuf, RpcError> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| rpc(&RenderLayersError::NoProject))
}

/// `editor.render_layers_get`.
fn render_layers_get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let root = project_root(world)?;
    Ok(layers_json(&root))
}

/// One `edits` entry of `editor.render_layers_edit`.
fn edit_from_json(value: &Value) -> Result<RenderLayerName, RpcError> {
    let bad = |why: &str| rpc(&RenderLayersError::BadEdit(why.to_owned()));
    let bit = value
        .get("bit")
        .and_then(Value::as_u64)
        .ok_or_else(|| bad("`bit` must be a number from 0 to 31"))?;
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("`name` must be a string (empty removes the name)"))?;
    Ok(RenderLayerName {
        bit: u32::try_from(bit).unwrap_or(u32::MAX),
        name: name.to_owned(),
    })
}

/// `editor.render_layers_edit { edits }`.
fn render_layers_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = project_root(world)?;
    let edits = params
        .get("edits")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            rpc(&RenderLayersError::BadEdit(
                "`edits` must be an array of { bit, name }".to_owned(),
            ))
        })?
        .iter()
        .map(edit_from_json)
        .collect::<Result<Vec<_>, _>>()?;
    edit(&root, &edits).map_err(|e| rpc(&e))?;
    Ok(layers_json(&root))
}

/// The render layer agent methods.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.render_layers_get",
                tool: "render_layers_get",
                description: "The open project's render layer names (config/render_layers.ron, format render-layers v1) as the Inspector's bit-layer grid of a render mask (Camera, LightLayers) shows them: every bit 0 to 31 with its name (Layer <bit> when unnamed) and whether the file names it. kept counts rows the file holds but does not show; error says why a file is not used (newer version, does not parse).",
                params: &[],
                result: "{ path, exists, count, layers: [{ bit, name, named }], kept, error? }",
                mutating: false,
                permission: Permission::Read,
            },
            render_layers_get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.render_layers_edit",
                tool: "render_layers_edit",
                description: "Name or unname render layer bits as Project settings > Render layers does: each edit sets a bit's name (1 to 32 characters, no surrounding spaces, unique) or removes it (empty name), in order, all or nothing. The file is created when missing and rewritten in canonical RON (comments are lost); masks in scenes are numbers, so nothing else changes. Not an undo step: rename back to undo.",
                params: &[ParamSchema {
                    name: "edits",
                    kind: "array",
                    required: true,
                    description: "[{ bit, name }]; an empty name removes the bit's name",
                }],
                result: "the editor.render_layers_get result after the edits",
                mutating: true,
                permission: Permission::EditScene,
            },
            render_layers_edit as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(bit: u32, name: &str) -> RenderLayerName {
        RenderLayerName {
            bit,
            name: name.to_owned(),
        }
    }

    #[test]
    fn parse_keeps_rows_it_does_not_show() {
        let read = parse(
            r#"(format_version: 1, layers: [
                (bit: 3, name: "Interior"), (bit: 0, name: "World"), (bit: 40, name: "Far"),
                (bit: 1, name: " pad"), (bit: 3, name: "Again"), (bit: 5, name: "World"),
            ])"#,
        )
        .unwrap_or_default();
        assert_eq!(read.layers, vec![name(0, "World"), name(3, "Interior")]);
        assert_eq!(read.kept.len(), 4);
        let names = read.names();
        assert_eq!(names.len(), 32);
        assert_eq!(names[0], "World");
        assert_eq!(names[1], "Layer 1");
        assert_eq!(names[3], "Interior");
        let again = parse(&to_text(&read)).unwrap_or_default();
        assert_eq!(again, read, "the kept rows round-trip");
    }

    #[test]
    fn newer_and_broken_files_are_refused() {
        assert_eq!(
            parse("(format_version: 2, layers: [])").map_err(|e| e.code()),
            Err("render_layers_read_only")
        );
        assert_eq!(
            parse("(layers: 5)").map_err(|e| e.code()),
            Err("render_layers_parse")
        );
        assert_eq!(
            parse("(format_version: 0)").map_err(|e| e.code()),
            Err("render_layers_parse")
        );
    }

    #[test]
    fn edits_name_unname_and_refuse_clashes() {
        let start = RenderLayersRead::default();
        let named = apply_edits(&start, &[name(2, "Sky"), name(0, "World")]).unwrap_or_default();
        assert_eq!(named.layers, vec![name(0, "World"), name(2, "Sky")]);
        let renamed = apply_edits(&named, &[name(2, "Clouds"), name(0, "")]).unwrap_or_default();
        assert_eq!(renamed.layers, vec![name(2, "Clouds")]);
        for bad in [
            name(32, "x"),
            name(1, "Sky "),
            name(1, ""),
            name(1, &"x".repeat(33)),
        ] {
            let result = apply_edits(&named, std::slice::from_ref(&bad));
            if bad.name.is_empty() {
                assert!(result.is_ok(), "removing an unnamed bit is a no-op");
            } else {
                assert_eq!(
                    result.map_err(|e| e.code()),
                    Err("render_layers_bad_edit"),
                    "{bad:?}"
                );
            }
        }
        assert_eq!(
            apply_edits(&named, &[name(5, "Sky")]).map_err(|e| e.code()),
            Err("render_layers_bad_edit"),
            "a name another bit has"
        );
        // Moving a name: unname the old bit first, in the same edit list.
        let moved = apply_edits(&named, &[name(2, ""), name(5, "Sky")]).unwrap_or_default();
        assert_eq!(moved.layers, vec![name(0, "World"), name(5, "Sky")]);
    }

    #[test]
    fn the_fingerprint_names_both_structs() {
        assert_eq!(
            render_layers_schema_fingerprint(),
            "format_version,layers;bit,name"
        );
    }
}
