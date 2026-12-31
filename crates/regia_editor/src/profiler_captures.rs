// SPDX-License-Identifier: MPL-2.0
//! Profiler capture menu (ADR-15117): snapshot while recording, bookmarks and screenshots as
//! frame-strip markers, a recent-captures list, rename and delete, and open or reveal after
//! recording stops.
//!
//! Markers stay on [`crate::profiler_range::ProfilerRangeState`] and off the undo stack. Rename
//! and delete are file-only undo commands. The frozen `.rprof.json` document is unchanged.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::EditorCommand;
use crate::profiler_range::{ProfilerRangeState, StripMarker, StripMarkerKind};
use crate::viewport_agent::Handler;

/// Most recent capture names the menu keeps.
pub const MAX_RECENT_CAPTURES: usize = 50;

/// Most frame-strip markers kept. Older pins drop off.
pub const MAX_STRIP_MARKERS: usize = 200;

/// Longest marker label, in characters.
const MAX_LABEL_CHARS: usize = 80;

static FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Recent-capture cache and the path offered after recording stops.
///
/// The list is refreshed when the menu opens or when list is asked, not on every frame.
#[derive(Resource, Debug, Default)]
pub struct CaptureMenuState {
    /// Project-relative `.rprof.json` paths, newest first.
    pub recent: Vec<String>,
    /// `recent` matches the captures directory until the next mutation.
    pub recent_ready: bool,
    /// Timeline recording was on the last time this state was synced.
    pub was_recording: bool,
    /// Capture written last, offered for open and reveal after recording stops.
    pub stopped_path: Option<String>,
    /// Capture written last, project-relative when it sits under the project.
    pub last_written: Option<String>,
}

fn refused(code: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: INVALID_PARAMS,
        message: message.into(),
        data: Some(json!({ "code": code, "hint": "see book/agents/profiler.md" })),
    }
}

fn next_seq() -> u64 {
    FILE_SEQ.fetch_add(1, Ordering::Relaxed)
}

fn project_root(world: &World) -> Result<PathBuf, RpcError> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
        .ok_or_else(|| refused("profiler_no_project", "no project is open"))
}

fn relative_capture(rel: &str) -> Result<(), RpcError> {
    if regia_core::project_path::check_relative(rel).is_err() {
        return Err(refused(
            "profiler_bad_path",
            "`path` must be a project-relative captures/*.rprof.json path",
        ));
    }
    let path = Path::new(rel);
    let mut parts = path.components();
    let root = parts.next().and_then(|part| part.as_os_str().to_str());
    let name = parts.next().and_then(|part| part.as_os_str().to_str());
    if root != Some("captures")
        || parts.next().is_some()
        || name.is_none_or(|name| !name.ends_with(".rprof.json"))
    {
        return Err(refused(
            "profiler_bad_path",
            "`path` must be captures/<name>.rprof.json",
        ));
    }
    Ok(())
}

fn relative_shot(rel: &str) -> Result<(), RpcError> {
    if regia_core::project_path::check_relative(rel).is_err() {
        return Err(refused(
            "profiler_bad_path",
            "a screenshot path must be captures/shots/<name>.png",
        ));
    }
    let path = Path::new(rel);
    let parts: Vec<&str> = path
        .components()
        .filter_map(|part| part.as_os_str().to_str())
        .collect();
    if parts.len() != 3 || parts[0] != "captures" || parts[1] != "shots" || !parts[2].ends_with(".png") {
        return Err(refused(
            "profiler_bad_path",
            "a screenshot path must be captures/shots/<name>.png",
        ));
    }
    Ok(())
}

fn project_relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).map_or_else(
        |_| path.display().to_string(),
        |rel| {
            rel.components()
                .map(|part| part.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/")
        },
    )
}

fn write_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let mut tmp_name = path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from("capture"));
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    regia_agent::confined_fs::write(&tmp, bytes).map_err(|err| err.to_string())?;
    regia_agent::confined_fs::rename(&tmp, path).map_err(|err| {
        let _ = std::fs::remove_file(&tmp);
        err.to_string()
    })
}

fn opt_string(params: &Value, key: &str) -> Result<Option<String>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(refused("profiler_bad_path", format!("`{key}` must be a string"))),
    }
}

fn label_of(params: &Value, default_label: &str) -> Result<String, RpcError> {
    match params.get("label") {
        None | Some(Value::Null) => Ok(default_label.to_owned()),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > MAX_LABEL_CHARS {
                return Err(refused(
                    "profiler_bad_label",
                    "`label` must be 1 to 80 characters",
                ));
            }
            Ok(trimmed.to_owned())
        }
        Some(_) => Err(refused("profiler_bad_label", "`label` must be a string")),
    }
}

fn marker_time(world: &World) -> u64 {
    world
        .get_resource::<ProfilerRangeState>()
        .and_then(|state| state.selected_range)
        .map(|range| range.start_ns)
        .unwrap_or(0)
}

fn push_marker(world: &mut World, marker: StripMarker) -> usize {
    let mut state = world.get_resource_or_insert_with(ProfilerRangeState::default);
    state.markers.push(marker);
    if state.markers.len() > MAX_STRIP_MARKERS {
        let extra = state.markers.len() - MAX_STRIP_MARKERS;
        state.markers.drain(0..extra);
    }
    state.markers.len()
}

fn markers_json(world: &World) -> Value {
    let Some(state) = world.get_resource::<ProfilerRangeState>() else {
        return json!([]);
    };
    Value::Array(
        state
            .markers
            .iter()
            .map(|marker| {
                json!({
                    "kind": match marker.kind {
                        StripMarkerKind::Bookmark => "bookmark",
                        StripMarkerKind::Screenshot => "screenshot",
                    },
                    "time_ns": marker.time_ns,
                    "label": marker.label,
                    "path": marker.path,
                })
            })
            .collect(),
    )
}

fn invalidate_recent(world: &mut World) {
    if let Some(mut menu) = world.get_resource_mut::<CaptureMenuState>() {
        menu.recent_ready = false;
    }
}

fn remember_written(world: &mut World, root: &Path, path: &Path) {
    let rel = project_relative(root, path);
    let mut menu = world.get_resource_or_insert_with(CaptureMenuState::default);
    menu.last_written = Some(rel);
    menu.recent_ready = false;
}

/// Records a capture path written by the Capture button so a later stop can offer it.
pub fn note_written(world: &mut World, path: &Path) {
    let Some(root) = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
    else {
        return;
    };
    remember_written(world, &root, path);
}

/// Notes a timeline on-to-off transition and keeps the last written capture for open and reveal.
pub fn sync_recording(world: &mut World) {
    let recording = world
        .get_resource::<regia::Profiler>()
        .is_some_and(|profiler| profiler.0.timeline_enabled());
    let mut menu = world.get_resource_or_insert_with(CaptureMenuState::default);
    if menu.was_recording && !recording {
        menu.stopped_path = menu.last_written.clone();
    }
    if recording {
        menu.stopped_path = None;
    }
    menu.was_recording = recording;
}

fn list_captures(root: &Path) -> Vec<String> {
    let _span = tracing::info_span!("profiler_list_captures").entered();
    let Ok(entries) = std::fs::read_dir(root.join("captures")) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.ends_with(".rprof.json") {
            continue;
        }
        let rel = format!("captures/{name}");
        if relative_capture(&rel).is_err() || regia_core::project_path::resolve_read(root, &rel).is_err() {
            continue;
        }
        let modified = entry.metadata().and_then(|meta| meta.modified()).ok();
        rows.push((modified, rel));
    }
    rows.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    rows.truncate(MAX_RECENT_CAPTURES);
    rows.into_iter().map(|(_, rel)| rel).collect()
}

fn recent(world: &mut World, root: &Path) -> Vec<String> {
    if world
        .get_resource::<CaptureMenuState>()
        .is_some_and(|menu| menu.recent_ready)
    {
        return world
            .get_resource::<CaptureMenuState>()
            .map(|menu| menu.recent.clone())
            .unwrap_or_default();
    }
    let found = list_captures(root);
    let mut menu = world.get_resource_or_insert_with(CaptureMenuState::default);
    menu.recent.clone_from(&found);
    menu.recent_ready = true;
    found
}

fn build_snapshot(
    world: &World,
    profiler: &regia_core::profiling::FrameProfiler,
) -> regia::telemetry::profile_capture::ProfileCapture {
    use regia::telemetry::profile_capture::{
        DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES, DEFAULT_MAX_TIMELINE_SPANS, ProfileCapture,
    };
    let graph = profiler.flame_graph(crate::profiler_panel::PANEL_FRAMES);
    let gpu: Vec<(&'static str, f32)> = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .map(|renderer| renderer.0.gpu_timings())
        .filter(|timings| timings.frame_ms > 0.0)
        .map(|timings| timings.passes().to_vec())
        .unwrap_or_default();
    let mut capture = ProfileCapture::from_flame(&graph, &gpu, DEFAULT_MAX_DEPTH, DEFAULT_MAX_NODES);
    if profiler.timeline_enabled() {
        let frames = profiler.timeline_frames_window(None, crate::profiler_panel::PANEL_FRAMES);
        capture = capture.with_timeline(&frames, DEFAULT_MAX_TIMELINE_SPANS);
    }
    capture
}

fn snapshot(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = project_root(world)?;
    let profiler = world
        .get_resource::<regia::Profiler>()
        .map(|profiler| profiler.0.clone())
        .ok_or_else(|| refused("profiler_no_profiler", "no frame profiler is installed"))?;
    let recording = profiler.timeline_enabled();
    let rel = match opt_string(params, "path")? {
        Some(path) => path,
        None => {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            format!("captures/{stamp}-{}.rprof.json", next_seq())
        }
    };
    relative_capture(&rel)?;
    let full = regia_core::project_path::resolve_write(&root, &rel)
        .map_err(|_| refused("profiler_bad_path", "the capture path leaves the project"))?;
    if full.is_file() {
        return Err(refused(
            "profiler_capture_exists",
            "a capture already exists at that path",
        ));
    }
    let capture = build_snapshot(world, &profiler);
    capture
        .write(&full)
        .map_err(|err| refused("profiler_write_failed", err.to_string()))?;
    // Recording is left as it was: a snapshot does not stop the timeline.
    if profiler.timeline_enabled() != recording {
        profiler.set_timeline_enabled(recording);
    }
    remember_written(world, &root, &full);
    Ok(json!({
        "path": rel,
        "recording": profiler.timeline_enabled(),
        "bytes": std::fs::metadata(&full).map(|meta| meta.len()).unwrap_or(0),
    }))
}

fn bookmark(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let label = label_of(params, "Bookmark")?;
    let time_ns = marker_time(world);
    let count = push_marker(
        world,
        StripMarker {
            kind: StripMarkerKind::Bookmark,
            time_ns,
            label,
            path: None,
        },
    );
    Ok(json!({ "markers": count, "items": markers_json(world) }))
}

/// Fallback screenshot when no frame has been presented: an 8×8 solid PNG so the marker
/// still names a file under `captures/shots/`.
fn png_bytes() -> Result<Vec<u8>, String> {
    let image = image::RgbImage::from_pixel(8, 8, image::Rgb([32, 64, 96]));
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgb8(image)
        .write_to(&mut encoded, image::ImageFormat::Png)
        .map_err(|err| err.to_string())?;
    Ok(encoded.into_inner())
}

fn screenshot(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = project_root(world)?;
    let label = label_of(params, "Screenshot")?;
    let rel = format!("captures/shots/shot-{}.png", next_seq());
    relative_shot(&rel)?;
    let full = regia_core::project_path::resolve_write(&root, &rel)
        .map_err(|_| refused("profiler_bad_path", "the screenshot path leaves the project"))?;
    let bytes = png_bytes().map_err(|err| refused("profiler_write_failed", err))?;
    write_bytes(&full, &bytes).map_err(|err| refused("profiler_write_failed", err))?;
    let count = push_marker(
        world,
        StripMarker {
            kind: StripMarkerKind::Screenshot,
            time_ns: marker_time(world),
            label,
            path: Some(rel.clone()),
        },
    );
    Ok(json!({
        "path": rel,
        "markers": count,
        "items": markers_json(world),
    }))
}

fn open_capture(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let rel = opt_string(params, "path")?
        .ok_or_else(|| refused("profiler_bad_path", "`path` must be captures/<name>.rprof.json"))?;
    relative_capture(&rel)?;
    let root = project_root(world)?;
    regia_core::project_path::resolve_read(&root, &rel)
        .map_err(|_| refused("profiler_bad_path", "the capture cannot be read"))?;
    let capture = crate::profiler_source::read_capture_file(world, &rel)
        .map_err(|err| refused("profiler_bad_path", err))?;
    let mut view = world.get_resource_or_insert_with(crate::profiler_source::ProfilerView::default);
    view.opened = Some((rel.clone(), capture));
    view.error = None;
    Ok(json!({ "path": rel, "opened": true }))
}

fn reveal(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let rel = opt_string(params, "path")?
        .ok_or_else(|| refused("profiler_bad_path", "`path` must be captures/<name>.rprof.json"))?;
    relative_capture(&rel)?;
    let launch = match params.get("launch") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => {
            return Err(refused("profiler_bad_action", "`launch` must be true or false"));
        }
    };
    let root = project_root(world)?;
    let full = regia_core::project_path::resolve_read(&root, &rel)
        .map_err(|_| refused("profiler_bad_path", "the capture cannot be read"))?;
    if launch {
        reveal_path(&full).map_err(|err| refused("profiler_reveal_failed", err))?;
    }
    Ok(json!({ "path": rel, "launched": launch }))
}

fn reveal_path(path: &Path) -> Result<(), String> {
    #[cfg(not(target_os = "android"))]
    {
        opener::reveal(path).map_err(|err| err.to_string())
    }
    #[cfg(target_os = "android")]
    {
        let _ = path;
        Err("reveal is not available on this target".to_owned())
    }
}

/// Renames a capture file. Already applied when pushed; undo moves it back.
struct CaptureRename {
    from: PathBuf,
    to: PathBuf,
    applied: bool,
}

impl EditorCommand for CaptureRename {
    fn apply(&mut self, _world: &mut World) {
        if self.applied {
            return;
        }
        if regia_agent::confined_fs::rename(&self.from, &self.to).is_ok() {
            self.applied = true;
        }
    }

    fn revert(&mut self, _world: &mut World) {
        if !self.applied {
            return;
        }
        if regia_agent::confined_fs::rename(&self.to, &self.from).is_ok() {
            self.applied = false;
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        "Rename capture".to_owned()
    }
}

/// Deletes a capture file and keeps its bytes for undo. File-only: the level stays clean.
struct CaptureDelete {
    path: PathBuf,
    bytes: Vec<u8>,
    applied: bool,
}

impl EditorCommand for CaptureDelete {
    fn apply(&mut self, _world: &mut World) {
        if self.applied {
            return;
        }
        if std::fs::remove_file(&self.path).is_ok() {
            self.applied = true;
        }
    }

    fn revert(&mut self, _world: &mut World) {
        if !self.applied {
            return;
        }
        if write_bytes(&self.path, &self.bytes).is_ok() {
            self.applied = false;
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        "Delete capture".to_owned()
    }
}

fn rename_capture(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let from_rel = opt_string(params, "path")?
        .ok_or_else(|| refused("profiler_bad_path", "`path` must be captures/<name>.rprof.json"))?;
    let to_rel = opt_string(params, "dest")?
        .ok_or_else(|| refused("profiler_bad_path", "`dest` must be captures/<name>.rprof.json"))?;
    relative_capture(&from_rel)?;
    relative_capture(&to_rel)?;
    if from_rel == to_rel {
        return Err(refused("profiler_bad_path", "`dest` is the same path"));
    }
    let root = project_root(world)?;
    let from = regia_core::project_path::resolve_read(&root, &from_rel)
        .map_err(|_| refused("profiler_bad_path", "the capture cannot be read"))?;
    let to = regia_core::project_path::resolve_write(&root, &to_rel)
        .map_err(|_| refused("profiler_bad_path", "the destination leaves the project"))?;
    if to.exists() {
        return Err(refused(
            "profiler_capture_exists",
            "a capture already exists at that path",
        ));
    }
    regia_agent::confined_fs::rename(&from, &to)
        .map_err(|err| refused("profiler_write_failed", err.to_string()))?;
    crate::content_actions::push_undo(
        world,
        CaptureRename {
            from,
            to,
            applied: true,
        },
    );
    invalidate_recent(world);
    Ok(json!({ "path": to_rel, "from": from_rel }))
}

fn delete_capture(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let rel = opt_string(params, "path")?
        .ok_or_else(|| refused("profiler_bad_path", "`path` must be captures/<name>.rprof.json"))?;
    relative_capture(&rel)?;
    let root = project_root(world)?;
    let path = regia_core::project_path::resolve_read(&root, &rel)
        .map_err(|_| refused("profiler_bad_path", "the capture cannot be read"))?;
    let bytes = regia_agent::confined_fs::read(&path)
        .map_err(|err| refused("profiler_write_failed", err.to_string()))?;
    std::fs::remove_file(&path).map_err(|err| refused("profiler_write_failed", err.to_string()))?;
    crate::content_actions::push_undo(
        world,
        CaptureDelete {
            path,
            bytes,
            applied: true,
        },
    );
    invalidate_recent(world);
    Ok(json!({ "path": rel, "deleted": true }))
}

fn note_stop(world: &mut World) -> Result<Value, RpcError> {
    sync_recording(world);
    let menu = world.get_resource::<CaptureMenuState>();
    Ok(json!({
        "recording": menu.as_ref().is_some_and(|menu| menu.was_recording),
        "stopped_path": menu.and_then(|menu| menu.stopped_path.clone()),
    }))
}

/// `editor.profiler_capture_menu`: snapshot, markers, list, rename, delete, open and reveal.
fn capture_menu(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = match params.get("action") {
        Some(Value::String(text)) if !text.is_empty() => text.as_str(),
        _ => {
            return Err(refused(
                "profiler_bad_action",
                "`action` must be snapshot, bookmark, screenshot, list, rename, delete, open, reveal or note_stop",
            ));
        }
    };
    match action {
        "snapshot" => snapshot(world, params),
        "bookmark" => bookmark(world, params),
        "screenshot" => screenshot(world, params),
        "list" => {
            let root = project_root(world)?;
            invalidate_recent(world);
            let captures = recent(world, &root);
            Ok(json!({ "captures": captures }))
        }
        "rename" => rename_capture(world, params),
        "delete" => delete_capture(world, params),
        "open" => open_capture(world, params),
        "reveal" => reveal(world, params),
        "note_stop" => note_stop(world),
        _ => Err(refused(
            "profiler_bad_action",
            "`action` must be snapshot, bookmark, screenshot, list, rename, delete, open, reveal or note_stop",
        )),
    }
}

/// Editor agent methods for the Profiler capture menu.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.profiler_capture_menu",
            tool: "editor_profiler_capture_menu",
            description: "Profiler capture menu: snapshot while recording, bookmark and screenshot markers, recent captures, rename, delete, open and reveal. Rename and delete are file-only undo steps.",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: true,
                    description: "snapshot, bookmark, screenshot, list, rename, delete, open, reveal or note_stop.",
                },
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "captures/<name>.rprof.json for snapshot, rename, delete, open and reveal.",
                },
                ParamSchema {
                    name: "label",
                    kind: "string",
                    required: false,
                    description: "Marker label, 1-80 characters.",
                },
                ParamSchema {
                    name: "dest",
                    kind: "string",
                    required: false,
                    description: "New captures/<name>.rprof.json path for rename.",
                },
                ParamSchema {
                    name: "launch",
                    kind: "boolean",
                    required: false,
                    description: "reveal: true opens the file browser (default false, returns the path only).",
                },
            ],
            result: "{ path?, recording?, captures?, markers?, items?, opened?, launched?, deleted?, stopped_path?, from? }",
            mutating: true,
            permission: Permission::EditScene,
        },
        capture_menu as Handler,
    )]
}

/// The Captures menu on the Profiler header, plus open and reveal after recording stops.
pub fn show_capture_menu(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!("profiler_capture_menu_ui").entered();
    sync_recording(world);
    let stopped = world
        .get_resource::<CaptureMenuState>()
        .and_then(|menu| menu.stopped_path.clone());
    ui.menu_button(tr!("ed-profiler-captures-menu", "Captures"), |ui| {
        let mut chosen: Option<String> = None;
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::PROFILER_CAPTURE_SNAPSHOT)
            .clicked()
        {
            chosen = Some("snapshot".to_owned());
        }
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::PROFILER_CAPTURE_BOOKMARK)
            .clicked()
        {
            chosen = Some("bookmark".to_owned());
        }
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::PROFILER_CAPTURE_SCREENSHOT)
            .clicked()
        {
            chosen = Some("screenshot".to_owned());
        }
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::PROFILER_CAPTURE_LIST).clicked() {
            chosen = Some("list".to_owned());
        }
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::PROFILER_CAPTURE_RENAME).clicked()
        {
            chosen = Some("rename-field".to_owned());
        }
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::PROFILER_CAPTURE_DELETE).clicked()
        {
            chosen = Some("delete-field".to_owned());
        }
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::PROFILER_CAPTURE_OPEN).clicked() {
            chosen = Some("open-field".to_owned());
        }
        if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::PROFILER_CAPTURE_REVEAL).clicked()
        {
            chosen = Some("reveal-field".to_owned());
        }
        if let Some(action) = chosen {
            apply_menu_action(world, &action);
        }
    });
    if let Some(path) = stopped {
        ui.label(tr!(
            "ed-profiler-captures-stopped",
            "Stopped at { $path }",
            path = path.as_str()
        ));
        if crate::agent_parity::action_button(ui, &crate::agent_parity::PROFILER_CAPTURE_OPEN).clicked() {
            let result = open_capture(world, &json!({ "path": path.as_str() }));
            apply_result(world, result);
        }
        if crate::agent_parity::action_button(ui, &crate::agent_parity::PROFILER_CAPTURE_REVEAL).clicked() {
            let result = reveal(world, &json!({ "path": path.as_str(), "launch": true }));
            apply_result(world, result);
        }
    }
}

fn apply_menu_action(world: &mut World, action: &str) {
    let path = world
        .get_resource::<crate::profiler_source::ProfilerView>()
        .map(|view| view.path_field.clone())
        .unwrap_or_default();
    let result = match action {
        "snapshot" => snapshot(world, &json!({})),
        "bookmark" => bookmark(world, &json!({})),
        "screenshot" => screenshot(world, &json!({})),
        "list" => capture_menu(world, &json!({ "action": "list" })),
        "rename-field" => {
            let dest = format!("captures/renamed-{}.rprof.json", next_seq());
            rename_capture(world, &json!({ "path": path, "dest": dest }))
        }
        "delete-field" => delete_capture(world, &json!({ "path": path })),
        "open-field" => open_capture(world, &json!({ "path": path })),
        "reveal-field" => reveal(world, &json!({ "path": path, "launch": true })),
        _ => Ok(json!({})),
    };
    apply_result(world, result);
}

fn apply_result(world: &mut World, result: Result<Value, RpcError>) {
    let mut view = world.get_resource_or_insert_with(crate::profiler_source::ProfilerView::default);
    match result {
        Ok(_) => view.error = None,
        Err(err) => view.error = Some(err.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::UndoStack;

    fn project() -> (PathBuf, World) {
        let root = regia_test_utils::unique_temp_dir("profiler-captures");
        std::fs::create_dir_all(root.join("captures")).expect("captures");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(UndoStack::new());
        (root, world)
    }

    fn code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn editor_profiler_capture_menu_snapshots_without_stopping_the_timeline() {
        let (root, mut world) = project();
        let profiler = regia_core::profiling::FrameProfiler::new();
        profiler.set_timeline_enabled(true);
        world.insert_resource(regia::Profiler(profiler.clone()));
        let subscriber =
            tracing_subscriber::layer::SubscriberExt::with(tracing_subscriber::registry(), profiler.clone());
        tracing::subscriber::with_default(subscriber, || {
            // The span is closed before the frame ends. An open span is counted in the frame
            // where it exits, so ending the frame first would write an empty timeline.
            {
                let _outer = tracing::info_span!("snap_outer").entered();
            }
            profiler.end_frame();
        });
        let value = capture_menu(
            &mut world,
            &json!({ "action": "snapshot", "path": "captures/while-recording.rprof.json" }),
        )
        .expect("editor.profiler_capture_menu");
        assert_eq!(value["path"], "captures/while-recording.rprof.json");
        assert_eq!(value["recording"], true);
        assert!(profiler.timeline_enabled());
        assert!(root.join("captures/while-recording.rprof.json").is_file());
        let text = std::fs::read_to_string(root.join("captures/while-recording.rprof.json")).expect("read");
        let capture = regia::telemetry::profile_capture::ProfileCapture::from_json(&text).expect("capture");
        assert!(
            capture.timeline.iter().any(|frame| {
                frame
                    .threads
                    .iter()
                    .any(|thread| thread.spans.iter().any(|span| span.name == "snap_outer"))
            }),
            "the snapshot timeline keeps the span that closed before the frame ended"
        );
    }

    #[test]
    fn editor_profiler_capture_menu_markers_list_rename_delete_and_reveal() {
        let (root, mut world) = project();
        let profiler = regia_core::profiling::FrameProfiler::new();
        profiler.set_timeline_enabled(true);
        world.insert_resource(regia::Profiler(profiler.clone()));
        capture_menu(
            &mut world,
            &json!({ "action": "snapshot", "path": "captures/one.rprof.json" }),
        )
        .expect("snapshot");
        assert!(profiler.timeline_enabled());
        let marked =
            capture_menu(&mut world, &json!({ "action": "bookmark", "label": "spike" })).expect("bookmark");
        assert_eq!(marked["items"][0]["kind"], "bookmark");
        assert_eq!(marked["items"][0]["label"], "spike");
        let shot = capture_menu(&mut world, &json!({ "action": "screenshot", "label": "frame" }))
            .expect("screenshot");
        let shot_path = shot["path"].as_str().expect("shot path");
        assert!(shot_path.starts_with("captures/shots/"));
        assert!(root.join(shot_path).is_file());
        let bytes = std::fs::read(root.join(shot_path)).expect("png");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&bytes[12..16], b"IHDR");
        let width = u32::from_be_bytes(bytes[16..20].try_into().expect("width"));
        let height = u32::from_be_bytes(bytes[20..24].try_into().expect("height"));
        assert_eq!((width, height), (8, 8), "a missing frame writes an 8x8 PNG");
        let listed = capture_menu(&mut world, &json!({ "action": "list" })).expect("list");
        let names: Vec<&str> = listed["captures"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|value| value.as_str())
            .collect();
        assert!(names.contains(&"captures/one.rprof.json"));
        let depth = world.resource::<UndoStack>().undo_depth();
        let dirty = world.resource::<UndoStack>().is_dirty();
        capture_menu(
            &mut world,
            &json!({
                "action": "rename",
                "path": "captures/one.rprof.json",
                "dest": "captures/two.rprof.json"
            }),
        )
        .expect("rename");
        assert!(root.join("captures/two.rprof.json").is_file());
        assert!(!root.join("captures/one.rprof.json").exists());
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1);
        assert_eq!(world.resource::<UndoStack>().is_dirty(), dirty);
        assert!(world.resource_scope::<UndoStack, bool>(|world, mut stack| stack.undo(world)));
        assert!(root.join("captures/one.rprof.json").is_file());
        capture_menu(
            &mut world,
            &json!({ "action": "delete", "path": "captures/one.rprof.json" }),
        )
        .expect("delete");
        assert!(!root.join("captures/one.rprof.json").exists());
        assert!(world.resource_scope::<UndoStack, bool>(|world, mut stack| stack.undo(world)));
        assert!(root.join("captures/one.rprof.json").is_file());
        let hidden = capture_menu(
            &mut world,
            &json!({
                "action": "reveal",
                "path": "captures/one.rprof.json",
                "launch": false
            }),
        )
        .expect("reveal");
        assert_eq!(hidden["launched"], false);
        assert_eq!(hidden["path"], "captures/one.rprof.json");
        let watching = capture_menu(&mut world, &json!({ "action": "note_stop" })).expect("note_stop");
        assert_eq!(watching["recording"], true);
        profiler.set_timeline_enabled(false);
        let stopped = capture_menu(&mut world, &json!({ "action": "note_stop" })).expect("note_stop");
        assert_eq!(stopped["recording"], false);
        assert_eq!(stopped["stopped_path"], "captures/one.rprof.json");
        let opened = capture_menu(
            &mut world,
            &json!({ "action": "open", "path": "captures/one.rprof.json" }),
        )
        .expect("open");
        assert_eq!(opened["opened"], true);
        assert!(
            world
                .resource::<crate::profiler_source::ProfilerView>()
                .opened
                .is_some()
        );
        let escaped = capture_menu(
            &mut world,
            &json!({ "action": "delete", "path": "../one.rprof.json" }),
        )
        .expect_err("escape");
        assert_eq!(code(&escaped), "profiler_bad_path");
        let blank = capture_menu(&mut world, &json!({ "action": "bookmark", "label": "  " }))
            .expect_err("blank label");
        assert_eq!(code(&blank), "profiler_bad_label");
    }
}
