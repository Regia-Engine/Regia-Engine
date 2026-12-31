// SPDX-License-Identifier: MPL-2.0
//! Preview of a staged proposal (ADR-16409).
//!
//! Chosen staged calls run through the same approval transaction as a real
//! approval, with audit and provenance writes suppressed. The scene is read
//! before and after. The transaction is then aborted, so the world, the undo
//! stack and the audit log stay as they were and the calls stay queued.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

use regia_ecs::prelude::*;
use regia_scene::format::{SceneEntity, SceneFile};
use serde_json::{Value, json};

use crate::agent_sessions::{
    Staged, StagedFinish, StagedRun, abort_staged, copy_staged_for_preview, error, run_staged,
};
use crate::command::{UndoScratch, UndoStack};
use crate::selection::Selection;

/// At most this many added, removed and changed entities in one diff.
const MAX_DIFF_ENTITIES: usize = 500;
/// At most this many fields on one changed entity.
const MAX_DIFF_FIELDS: usize = 50;
/// Shot files kept under `.regia/agent_sessions/preview`.
const MAX_PREVIEW_SHOTS: usize = 16;

static PREVIEW_SEQ: AtomicU64 = AtomicU64::new(1);

/// The last preview, so the panel can draw it without running the calls again.
#[derive(Resource)]
pub(crate) struct LastStagedPreview {
    session: u64,
    /// Scene before the staged calls. Kept so a later approval can be compared.
    #[cfg(test)]
    pub(crate) before: SceneFile,
    /// Scene after the staged calls, captured before the abort.
    #[cfg(test)]
    pub(crate) after: SceneFile,
    pub(crate) result: Value,
    before_file: Option<PathBuf>,
    after_file: Option<PathBuf>,
    before_tex: Option<egui::TextureHandle>,
    after_tex: Option<egui::TextureHandle>,
    before_tried: bool,
    after_tried: bool,
    /// How many previews have been stored. A repeated panel pass must not increment it twice.
    pub(crate) generation: u64,
}

/// One reflected field that differs.
struct FieldDiff {
    path: String,
    before: String,
    after: String,
}

/// One component (or the synthetic `name` / `parent` / `prefab_instance` row) in a change.
struct CompDiff {
    type_name: String,
    fields: Vec<FieldDiff>,
}

/// A differing entity, before the size cap.
struct EntityDiff {
    guid: String,
    name: Option<String>,
    components: Vec<CompDiff>,
}

/// `screenshots` when it is absent or a bool. Any other JSON type is `F0002`.
fn screenshots_flag(params: &Value) -> Result<bool, regia_agent::protocol::RpcError> {
    match params.get("screenshots") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(regia_agent::protocol::RpcError::invalid_params(
            "`screenshots` must be boolean",
        )),
    }
}

/// A viewport is open only when a device and a layout are already on the world
/// and the project has a root to store the shot under. Preview never creates a device.
fn viewport_open(world: &World) -> bool {
    world.contains_resource::<regia_render::RenderDevice>()
        && world.contains_resource::<crate::views::ViewportLayout>()
        && world
            .get_resource::<crate::agent_ext::EditorProject>()
            .and_then(|project| project.root.as_ref())
            .is_some()
}

/// PNG bytes of the active viewport, or `None` when no viewport is open or the capture fails.
pub(crate) fn capture_open_viewport(world: &mut World) -> Option<Vec<u8>> {
    if !viewport_open(world) {
        return None;
    }
    let device = world.get_resource::<regia_render::RenderDevice>()?.clone();
    let request = crate::viewport_agent::pane_request(world, &Value::Null).ok()?;
    let (image, _, _) = crate::screenshot::render_pane_tiles(&device, world, &request, true).ok()?;
    crate::screenshot::png_bytes(&image).ok()
}

fn read_scene(world: &mut World) -> Result<SceneFile, regia_agent::protocol::RpcError> {
    regia_scene::spawn::snapshot_scene(world, &regia_scene::spawn::SnapshotFilter::default())
        .map_err(|_| error("session_io", "Cannot read the scene"))
}

/// Undo seal and selection saved around the aborted transaction.
struct PreviewGuard {
    had_stack: bool,
    scratch: Option<UndoScratch>,
    selection: Option<Selection>,
    log_len: Option<usize>,
}

fn take_guard(world: &World) -> PreviewGuard {
    PreviewGuard {
        had_stack: world.contains_resource::<UndoStack>(),
        scratch: world.get_resource::<UndoStack>().map(UndoStack::preview_scratch),
        selection: world.get_resource::<Selection>().cloned(),
        log_len: world
            .get_resource::<regia_agent::ChangeLog>()
            .map(|log| log.records.len()),
    }
}

fn stack_is_empty(stack: &UndoStack) -> bool {
    stack.undo_depth() == 0
        && stack.redo_depth() == 0
        && stack.revision() == 0
        && stack.history().is_empty()
        && stack.transaction_label().is_none()
}

/// Puts back the seal, the audit mark, the selection and the provenance length.
/// A stack the preview inserted, and that is still empty, is removed.
fn restore_preview(world: &mut World, guard: PreviewGuard) {
    if let Some(scratch) = guard.scratch
        && let Some(mut stack) = world.get_resource_mut::<UndoStack>()
    {
        stack.restore_preview_scratch(scratch);
    }
    match guard.selection {
        Some(selection) => world.insert_resource(selection),
        None => {
            world.remove_resource::<Selection>();
        }
    }
    match guard.log_len {
        Some(len) => {
            if let Some(mut log) = world.get_resource_mut::<regia_agent::ChangeLog>()
                && log.records.len() > len
            {
                log.records.truncate(len);
            }
        }
        None => {
            world.remove_resource::<regia_agent::ChangeLog>();
        }
    }
    let remove_stack = !guard.had_stack && world.get_resource::<UndoStack>().is_some_and(stack_is_empty);
    if remove_stack {
        world.remove_resource::<UndoStack>();
    }
}

fn busy_error() -> regia_agent::protocol::RpcError {
    error(
        "session_staged_busy",
        "Another undo transaction is open; preview again after it ends",
    )
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn empty_diff() -> Value {
    json!({
        "added": [],
        "removed": [],
        "changed": [],
        "truncated": false,
    })
}

/// Which soft limit to report. A missing viewport wins over a truncated diff.
/// The staged call's own failure is applied by the caller and wins over both.
pub(crate) fn preview_limit_error(
    screenshots: bool,
    viewport: bool,
    truncated: bool,
) -> Option<&'static str> {
    if screenshots && !viewport {
        Some("session_preview_no_viewport")
    } else if truncated {
        Some("session_preview_too_large")
    } else {
        None
    }
}

struct ShotFile {
    relative: String,
    absolute: PathBuf,
}

fn store_shot(root: &Path, bytes: &[u8], side: &str) -> Option<ShotFile> {
    let dir = root.join(".regia/agent_sessions/preview");
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::warn!(target: "regia_editor", "staged preview directory was not created: {err}");
        return None;
    }
    let seq = PREVIEW_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("preview-{seq}-{side}.png");
    let absolute = dir.join(&name);
    if let Err(err) = crate::atomic_write::write_atomic(&absolute, bytes) {
        tracing::warn!(target: "regia_editor", "staged preview shot was not written: {err}");
        return None;
    }
    Some(ShotFile {
        relative: format!(".regia/agent_sessions/preview/{name}"),
        absolute,
    })
}

/// Deletes shot files beyond the newest `MAX_PREVIEW_SHOTS`, by modified time then name.
pub(crate) fn prune_preview_dir(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("png") {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let modified = entry
            .metadata()
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        files.push((modified, name, path));
    }
    files.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    for (_, _, path) in files.into_iter().skip(MAX_PREVIEW_SHOTS) {
        if let Err(err) = std::fs::remove_file(&path) {
            tracing::warn!(target: "regia_editor", "staged preview shot was not pruned: {err}");
        }
    }
}

fn write_shots(
    world: &World,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
) -> (Option<ShotFile>, Option<ShotFile>) {
    let Some(root) = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
    else {
        return (None, None);
    };
    let before = before.and_then(|bytes| store_shot(&root, bytes, "before"));
    let after = after.and_then(|bytes| store_shot(&root, bytes, "after"));
    if before.is_some() || after.is_some() {
        prune_preview_dir(&root.join(".regia/agent_sessions/preview"));
    }
    (before, after)
}

fn remember(
    world: &mut World,
    session: u64,
    before: SceneFile,
    after: SceneFile,
    result: &Value,
    before_file: Option<PathBuf>,
    after_file: Option<PathBuf>,
) {
    let generation = world
        .get_resource::<LastStagedPreview>()
        .map(|preview| preview.generation)
        .unwrap_or(0)
        .saturating_add(1);
    // The snapshots are only read by the approval-comparison test.
    #[cfg(not(test))]
    let _scenes = (before, after);
    world.insert_resource(LastStagedPreview {
        session,
        #[cfg(test)]
        before,
        #[cfg(test)]
        after,
        result: result.clone(),
        before_file,
        after_file,
        before_tex: None,
        after_tex: None,
        before_tried: false,
        after_tried: false,
        generation,
    });
}

struct ReplyParts<'a> {
    ok: bool,
    failed_at: Option<u64>,
    error: Option<&'a str>,
    diff: &'a Value,
    before_shot: Option<&'a str>,
    after_shot: Option<&'a str>,
    elapsed_ms: u64,
}

fn reply_json(parts: ReplyParts<'_>) -> Value {
    let mut value = json!({
        "ok": parts.ok,
        "diff": parts.diff,
        "screenshots": {
            "before": parts.before_shot,
            "after": parts.after_shot,
        },
        "elapsed_ms": parts.elapsed_ms,
    });
    if let Some(id) = parts.failed_at {
        value["failed_at"] = json!(id);
    }
    if let Some(message) = parts.error {
        value["error"] = json!(message);
    }
    value
}

/// Runs the chosen staged calls and aborts. Nothing is saved and the queue stays.
pub(crate) fn staged_preview(
    world: &mut World,
    id: u64,
    params: &Value,
) -> Result<Value, regia_agent::protocol::RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "agent_staged_preview", session = id).entered();
    let started = Instant::now();
    // A non-bool is refused before the session lookup, so a missing session still reports F0002.
    let screenshots = screenshots_flag(params)?;
    let calls = copy_staged_for_preview(world, id, params)?;
    if world
        .get_resource::<UndoStack>()
        .and_then(|stack| stack.transaction_label())
        .is_some()
    {
        return Err(busy_error());
    }
    let before_scene = read_scene(world)?;
    let viewport = viewport_open(world);
    let before_png = capture_open_viewport(world);
    let guard = take_guard(world);
    world.insert_resource(regia_agent::AuditWritesSuppressed);
    let outcome = run_staged(world, &calls, StagedFinish::Hold);
    world.remove_resource::<regia_agent::AuditWritesSuppressed>();
    match outcome {
        Err(StagedRun::Busy) => Err(busy_error()),
        Err(StagedRun::Failed(index, cause)) => {
            // `run_staged` already aborted. Aborting again would report a missing transaction.
            restore_preview(world, guard);
            let (before_file, _) = write_shots(world, before_png.as_deref(), None);
            let diff = empty_diff();
            let value = reply_json(ReplyParts {
                ok: false,
                failed_at: calls.get(index).map(Staged::id),
                error: Some(cause.message.as_str()),
                diff: &diff,
                before_shot: before_file.as_ref().map(|shot| shot.relative.as_str()),
                after_shot: None,
                elapsed_ms: elapsed_ms(started),
            });
            remember(
                world,
                id,
                before_scene.clone(),
                before_scene,
                &value,
                before_file.map(|shot| shot.absolute),
                None,
            );
            Ok(value)
        }
        Ok(()) => {
            let after_scene = match read_scene(world) {
                Ok(scene) => scene,
                Err(err) => {
                    abort_staged(world);
                    restore_preview(world, guard);
                    return Err(err);
                }
            };
            let after_png = capture_open_viewport(world);
            abort_staged(world);
            restore_preview(world, guard);
            let diff = diff_scenes(&before_scene, &after_scene);
            let truncated = diff.truncated;
            let limit = preview_limit_error(screenshots, viewport, truncated);
            let (before_file, after_file) = write_shots(world, before_png.as_deref(), after_png.as_deref());
            let value = reply_json(ReplyParts {
                ok: true,
                failed_at: None,
                error: limit,
                diff: &diff.value,
                before_shot: before_file.as_ref().map(|shot| shot.relative.as_str()),
                after_shot: after_file.as_ref().map(|shot| shot.relative.as_str()),
                elapsed_ms: elapsed_ms(started),
            });
            remember(
                world,
                id,
                before_scene,
                after_scene,
                &value,
                before_file.map(|shot| shot.absolute),
                after_file.map(|shot| shot.absolute),
            );
            Ok(value)
        }
    }
}

fn guid_text(entity: &SceneEntity) -> String {
    entity.guid.to_string()
}

fn display_name(before: &SceneEntity, after: &SceneEntity) -> Option<String> {
    after.name.clone().or_else(|| before.name.clone())
}

fn push_field(fields: &mut Vec<FieldDiff>, path: &str, before: String, after: String) {
    fields.push(FieldDiff {
        path: path.to_string(),
        before,
        after,
    });
}

fn ron_text(value: &ron::Value) -> String {
    ron::ser::to_string(value).unwrap_or_default()
}

fn key_text(key: &ron::Value) -> String {
    match key {
        ron::Value::String(text) => text.clone(),
        other => ron_text(other),
    }
}

fn child_key(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_string()
    } else {
        format!("{path}.{key}")
    }
}

fn child_index(path: &str, index: usize) -> String {
    if path.is_empty() {
        format!("[{index}]")
    } else {
        format!("{path}[{index}]")
    }
}

/// Walks two RON values. A missing side is one raw field. Equal values emit nothing.
fn diff_values(
    before: Option<&ron::Value>,
    after: Option<&ron::Value>,
    path: &str,
    fields: &mut Vec<FieldDiff>,
) {
    match (before, after) {
        (Some(left), Some(right)) if left == right => {}
        (Some(ron::Value::Map(left)), Some(ron::Value::Map(right))) => {
            let mut keys: Vec<ron::Value> = left.iter().map(|(key, _)| key.clone()).collect();
            for (key, _) in right.iter() {
                if !keys.iter().any(|seen| seen == key) {
                    keys.push(key.clone());
                }
            }
            keys.sort_by_key(key_text);
            for key in keys {
                let left_value = left
                    .iter()
                    .find(|(candidate, _)| *candidate == &key)
                    .map(|(_, value)| value);
                let right_value = right
                    .iter()
                    .find(|(candidate, _)| *candidate == &key)
                    .map(|(_, value)| value);
                diff_values(left_value, right_value, &child_key(path, &key_text(&key)), fields);
            }
        }
        (Some(ron::Value::Seq(left)), Some(ron::Value::Seq(right))) => {
            let len = left.len().max(right.len());
            for index in 0..len {
                diff_values(
                    left.get(index),
                    right.get(index),
                    &child_index(path, index),
                    fields,
                );
            }
        }
        (Some(left), None) => push_field(fields, path, ron_text(left), String::new()),
        (None, Some(right)) => push_field(fields, path, String::new(), ron_text(right)),
        (Some(left), Some(right)) => push_field(fields, path, ron_text(left), ron_text(right)),
        (None, None) => {}
    }
}

fn diff_raw(before: &str, after: &str) -> Vec<FieldDiff> {
    if before == after {
        return Vec::new();
    }
    match (
        ron::from_str::<ron::Value>(before),
        ron::from_str::<ron::Value>(after),
    ) {
        (Ok(left), Ok(right)) if left == right => Vec::new(),
        (Ok(left), Ok(right)) => {
            let mut fields = Vec::new();
            diff_values(Some(&left), Some(&right), "", &mut fields);
            fields
        }
        _ => vec![FieldDiff {
            path: String::new(),
            before: before.to_string(),
            after: after.to_string(),
        }],
    }
}

fn component_fields(before: Option<&str>, after: Option<&str>) -> Vec<FieldDiff> {
    match (before, after) {
        (Some(left), Some(right)) => diff_raw(left, right),
        (Some(left), None) => vec![FieldDiff {
            path: String::new(),
            before: left.to_string(),
            after: String::new(),
        }],
        (None, Some(right)) => vec![FieldDiff {
            path: String::new(),
            before: String::new(),
            after: right.to_string(),
        }],
        (None, None) => Vec::new(),
    }
}

fn prefab_text(entity: &SceneEntity) -> String {
    entity
        .prefab_instance
        .as_ref()
        .and_then(|instance| ron::ser::to_string(instance).ok())
        .unwrap_or_default()
}

fn diff_entity(before: &SceneEntity, after: &SceneEntity) -> Option<EntityDiff> {
    let mut components = Vec::new();
    if before.name != after.name {
        components.push(CompDiff {
            type_name: "name".to_string(),
            fields: vec![FieldDiff {
                path: String::new(),
                before: before.name.clone().unwrap_or_default(),
                after: after.name.clone().unwrap_or_default(),
            }],
        });
    }
    if before.parent != after.parent {
        components.push(CompDiff {
            type_name: "parent".to_string(),
            fields: vec![FieldDiff {
                path: String::new(),
                before: before.parent.map(|guid| guid.to_string()).unwrap_or_default(),
                after: after.parent.map(|guid| guid.to_string()).unwrap_or_default(),
            }],
        });
    }
    let mut types: Vec<&str> = before.components.keys().map(String::as_str).collect();
    for key in after.components.keys() {
        if !types.contains(&key.as_str()) {
            types.push(key.as_str());
        }
    }
    types.sort_unstable();
    for type_name in types {
        let left = before.components.get(type_name).map(|raw| raw.get_ron());
        let right = after.components.get(type_name).map(|raw| raw.get_ron());
        let fields = component_fields(left, right);
        if !fields.is_empty() {
            components.push(CompDiff {
                type_name: type_name.to_string(),
                fields,
            });
        }
    }
    if before.prefab_instance != after.prefab_instance {
        components.push(CompDiff {
            type_name: "prefab_instance".to_string(),
            fields: vec![FieldDiff {
                path: String::new(),
                before: prefab_text(before),
                after: prefab_text(after),
            }],
        });
    }
    if components.is_empty() {
        None
    } else {
        Some(EntityDiff {
            guid: guid_text(after),
            name: display_name(before, after),
            components,
        })
    }
}

fn trim_fields(components: &mut Vec<CompDiff>) -> bool {
    let total: usize = components.iter().map(|component| component.fields.len()).sum();
    if total <= MAX_DIFF_FIELDS {
        return false;
    }
    let mut left = MAX_DIFF_FIELDS;
    let mut kept = Vec::new();
    for mut component in components.drain(..) {
        if left == 0 {
            break;
        }
        if component.fields.len() > left {
            component.fields.truncate(left);
        }
        left -= component.fields.len();
        if !component.fields.is_empty() {
            kept.push(component);
        }
    }
    *components = kept;
    true
}

fn take_rows(rows: Vec<EntityDiff>, budget: &mut usize) -> Vec<EntityDiff> {
    let count = rows.len().min(*budget);
    *budget = budget.saturating_sub(count);
    rows.into_iter().take(count).collect()
}

fn entity_json(row: &EntityDiff, changed: bool) -> Value {
    let mut value = json!({
        "guid": row.guid,
        "name": row.name,
    });
    if changed {
        value["components"] = json!(
            row.components
                .iter()
                .map(|component| json!({
                    "type": component.type_name,
                    "fields": component.fields.iter().map(|field| json!({
                        "path": field.path,
                        "before": field.before,
                        "after": field.after,
                    })).collect::<Vec<_>>()
                }))
                .collect::<Vec<_>>()
        );
    }
    value
}

struct SceneDiff {
    value: Value,
    truncated: bool,
}

/// Reflection diff of two scene snapshots. Resources are not compared.
/// Added, removed and changed rows are each sorted by guid. The first 500
/// entities and the first 50 fields of each changed entity are kept.
fn diff_scenes(before: &SceneFile, after: &SceneFile) -> SceneDiff {
    let mut before_rows = std::collections::BTreeMap::<String, &SceneEntity>::new();
    for entity in &before.entities {
        before_rows.insert(guid_text(entity), entity);
    }
    let mut after_rows = std::collections::BTreeMap::<String, &SceneEntity>::new();
    for entity in &after.entities {
        after_rows.insert(guid_text(entity), entity);
    }
    let mut added = Vec::new();
    for (guid, entity) in &after_rows {
        if !before_rows.contains_key(guid) {
            added.push(EntityDiff {
                guid: guid.clone(),
                name: entity.name.clone(),
                components: Vec::new(),
            });
        }
    }
    let mut removed = Vec::new();
    for (guid, entity) in &before_rows {
        if !after_rows.contains_key(guid) {
            removed.push(EntityDiff {
                guid: guid.clone(),
                name: entity.name.clone(),
                components: Vec::new(),
            });
        }
    }
    let mut changed = Vec::new();
    for (guid, before_entity) in &before_rows {
        if let Some(after_entity) = after_rows.get(guid)
            && let Some(diff) = diff_entity(before_entity, after_entity)
        {
            changed.push(diff);
        }
    }
    added.sort_by(|left, right| left.guid.cmp(&right.guid));
    removed.sort_by(|left, right| left.guid.cmp(&right.guid));
    changed.sort_by(|left, right| left.guid.cmp(&right.guid));
    let total = added.len() + removed.len() + changed.len();
    let mut budget = MAX_DIFF_ENTITIES;
    let added = take_rows(added, &mut budget);
    let removed = take_rows(removed, &mut budget);
    let mut changed = take_rows(changed, &mut budget);
    let mut truncated = total > MAX_DIFF_ENTITIES;
    for row in &mut changed {
        if trim_fields(&mut row.components) {
            truncated = true;
        }
    }
    SceneDiff {
        value: json!({
            "added": added.iter().map(|row| entity_json(row, false)).collect::<Vec<_>>(),
            "removed": removed.iter().map(|row| entity_json(row, false)).collect::<Vec<_>>(),
            "changed": changed.iter().map(|row| entity_json(row, true)).collect::<Vec<_>>(),
            "truncated": truncated,
        }),
        truncated,
    }
}

fn load_shot(ctx: &egui::Context, path: &Path) -> Option<egui::TextureHandle> {
    let bytes = regia_agent::confined_fs::read(path).ok()?;
    let image = image::load_from_memory(&bytes).ok()?.to_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    let color = egui::ColorImage::from_rgba_unmultiplied(size, image.as_raw());
    Some(ctx.load_texture(path.display().to_string(), color, egui::TextureOptions::LINEAR))
}

fn ensure_texture(
    ctx: &egui::Context,
    slot: &mut Option<egui::TextureHandle>,
    tried: &mut bool,
    path: Option<&Path>,
) {
    if *tried {
        return;
    }
    *tried = true;
    if let Some(path) = path {
        *slot = load_shot(ctx, path);
    }
}

fn clip_text(text: &str) -> String {
    if text.chars().count() > 160 {
        text.chars().take(160).chain(std::iter::once('…')).collect()
    } else {
        text.to_string()
    }
}

fn show_shot(ui: &mut egui::Ui, label: &str, texture: Option<&egui::TextureHandle>) {
    ui.vertical(|ui| {
        ui.label(label);
        if let Some(texture) = texture {
            ui.add(egui::Image::from_texture(texture).max_width(280.0));
        }
    });
}

fn show_diff(ui: &mut egui::Ui, diff: &Value) {
    if diff["truncated"] == true {
        ui.label(tr!("ed-agent-staged-preview-truncated", "Truncated"));
    }
    egui::ScrollArea::vertical()
        .id_salt("agent-staged-preview-diff")
        .max_height(160.0)
        .show(ui, |ui| {
            for row in diff["added"].as_array().into_iter().flatten() {
                ui.label(tr!(
                    "ed-agent-staged-preview-added",
                    "Added { $name }",
                    name = row["name"].as_str().unwrap_or(row["guid"].as_str().unwrap_or(""))
                ));
            }
            for row in diff["removed"].as_array().into_iter().flatten() {
                ui.label(tr!(
                    "ed-agent-staged-preview-removed",
                    "Removed { $name }",
                    name = row["name"].as_str().unwrap_or(row["guid"].as_str().unwrap_or(""))
                ));
            }
            let changed = tr!("ed-agent-staged-preview-changed", "Changed");
            for row in diff["changed"].as_array().into_iter().flatten() {
                let title = row["name"].as_str().unwrap_or(row["guid"].as_str().unwrap_or(""));
                ui.collapsing(format!("{changed} {title}"), |ui| {
                    for component in row["components"].as_array().into_iter().flatten() {
                        let type_name = component["type"].as_str().unwrap_or("");
                        ui.label(type_name);
                        for field in component["fields"].as_array().into_iter().flatten() {
                            let path = field["path"].as_str().unwrap_or("");
                            let before = field["before"].as_str().unwrap_or("");
                            let after = field["after"].as_str().unwrap_or("");
                            ui.label(clip_text(&format!("{type_name} {path}: {before} -> {after}")));
                        }
                    }
                });
            }
        });
}

/// Preview button and the last diff. Returns the protocol action; the panel sends it once.
pub(crate) fn staged_list_controls(
    ui: &mut egui::Ui,
    world: &mut World,
    session: u64,
    any_checked: bool,
    checked: &[u64],
) -> Option<Value> {
    let clicked = crate::agent_parity::action_enabled(
        ui,
        any_checked,
        &crate::agent_parity::AGENT_STAGED_PREVIEW,
        None,
    )
    .clicked();
    if let Some(mut preview) = world.remove_resource::<LastStagedPreview>() {
        if preview.session == session {
            ensure_texture(
                ui.ctx(),
                &mut preview.before_tex,
                &mut preview.before_tried,
                preview.before_file.as_deref(),
            );
            ensure_texture(
                ui.ctx(),
                &mut preview.after_tex,
                &mut preview.after_tried,
                preview.after_file.as_deref(),
            );
            if let Some(message) = preview.result.get("error").and_then(Value::as_str) {
                ui.label(message);
            }
            ui.horizontal(|ui| {
                show_shot(
                    ui,
                    &tr!("ed-agent-staged-preview-before", "Before"),
                    preview.before_tex.as_ref(),
                );
                show_shot(
                    ui,
                    &tr!("ed-agent-staged-preview-after", "After"),
                    preview.after_tex.as_ref(),
                );
            });
            if let Some(diff) = preview.result.get("diff") {
                show_diff(ui, diff);
            }
        }
        world.insert_resource(preview);
    }
    if clicked && any_checked {
        Some(json!({
            "action": "staged_preview",
            "session": session,
            "items": checked,
            "screenshots": true,
        }))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_sessions::Mode;
    use crate::agent_sessions::tests::Harness;
    use regia_agent::protocol::{Request, Response};
    use regia_core::id::Guid;
    use serde_json::json;
    use std::time::Duration;

    fn raw_component(text: &str) -> Box<ron::value::RawValue> {
        ron::value::RawValue::from_ron(text).expect("ron").to_owned()
    }

    fn entity(guid: u128, name: Option<&str>) -> SceneEntity {
        SceneEntity {
            guid: Guid::from_u128(guid),
            name: name.map(str::to_owned),
            ..SceneEntity::default()
        }
    }

    #[test]
    fn staged_preview_screenshots_must_be_a_boolean() {
        let mut world = World::new();
        let err = crate::agent_sessions::agent_sessions(
            &mut world,
            &json!({"action": "staged_preview", "session": 1, "screenshots": "yes"}),
        )
        .expect_err("refused");
        assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS);
        assert_eq!(
            err.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("F0002")
        );
    }

    #[test]
    fn staged_preview_refuses_a_hosted_caller() {
        let mut world = World::new();
        world.insert_resource(regia_agent::scope::AgentCaller(std::sync::Arc::new(
            regia_agent::scope::ToolScope::new(
                "fixture",
                std::iter::empty::<regia_agent::schema::Permission>(),
                vec!["*".to_string()],
            ),
        )));
        let err = crate::agent_sessions::agent_sessions(
            &mut world,
            &json!({"action": "staged_preview", "session": 1}),
        )
        .expect_err("refused");
        assert_eq!(
            err.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("session_owner_only")
        );
    }

    #[test]
    fn staged_preview_capture_does_not_create_a_device() {
        let mut world = World::new();
        assert!(capture_open_viewport(&mut world).is_none());
        assert!(!world.contains_resource::<regia_render::RenderDevice>());
        assert!(!world.contains_resource::<crate::views::ViewportLayout>());
    }

    #[test]
    fn staged_preview_limit_error_prefers_a_missing_viewport() {
        assert_eq!(
            preview_limit_error(true, false, true),
            Some("session_preview_no_viewport")
        );
        assert_eq!(
            preview_limit_error(true, false, false),
            Some("session_preview_no_viewport")
        );
        assert_eq!(
            preview_limit_error(false, false, true),
            Some("session_preview_too_large")
        );
        assert_eq!(
            preview_limit_error(true, true, true),
            Some("session_preview_too_large")
        );
        assert_eq!(preview_limit_error(false, true, false), None);
    }

    #[test]
    fn staged_preview_identical_scenes_have_an_empty_diff() {
        let scene = SceneFile::default();
        let diff = diff_scenes(&scene, &scene);
        assert!(!diff.truncated);
        assert_eq!(diff.value["added"].as_array().map(Vec::len), Some(0));
        assert_eq!(diff.value["removed"].as_array().map(Vec::len), Some(0));
        assert_eq!(diff.value["changed"].as_array().map(Vec::len), Some(0));
    }

    #[test]
    fn staged_preview_name_and_parent_are_components() {
        let before = entity(1, Some("Crate"));
        let mut renamed = before.clone();
        renamed.name = Some("Box".to_string());
        let diff = diff_scenes(
            &SceneFile {
                entities: vec![before.clone()],
                ..SceneFile::default()
            },
            &SceneFile {
                entities: vec![renamed],
                ..SceneFile::default()
            },
        );
        let components = &diff.value["changed"][0]["components"];
        assert_eq!(components[0]["type"], "name");
        assert_eq!(components[0]["fields"][0]["before"], "Crate");
        assert_eq!(components[0]["fields"][0]["after"], "Box");

        let mut moved = before.clone();
        moved.parent = Some(Guid::from_u128(9));
        let diff = diff_scenes(
            &SceneFile {
                entities: vec![before],
                ..SceneFile::default()
            },
            &SceneFile {
                entities: vec![moved],
                ..SceneFile::default()
            },
        );
        assert_eq!(diff.value["changed"][0]["components"][0]["type"], "parent");
    }

    #[test]
    fn staged_preview_diff_stops_at_500_entities() {
        let mut after = SceneFile::default();
        let mut guids = Vec::new();
        for guid in 0..501u128 {
            let entity = entity(guid, Some("Extra"));
            guids.push(entity.guid.to_string());
            after.entities.push(entity);
        }
        guids.sort();
        let diff = diff_scenes(&SceneFile::default(), &after);
        assert!(diff.truncated);
        let added = diff.value["added"].as_array().expect("added");
        assert_eq!(added.len(), 500);
        let got: Vec<&str> = added.iter().filter_map(|row| row["guid"].as_str()).collect();
        assert_eq!(got, guids[..500]);
        assert!(!got.contains(&guids[500].as_str()));
    }

    #[test]
    fn staged_preview_diff_stops_at_50_fields() {
        let mut before = entity(1, Some("Bag"));
        let mut after = before.clone();
        let mut left = String::from("(");
        let mut right = String::from("(");
        for index in 0..51 {
            if index > 0 {
                left.push_str(", ");
                right.push_str(", ");
            }
            left.push_str(&format!("k{index:02}: 0"));
            right.push_str(&format!("k{index:02}: 1"));
        }
        left.push(')');
        right.push(')');
        before
            .components
            .insert("demo.Bag".to_string(), raw_component(&left));
        after
            .components
            .insert("demo.Bag".to_string(), raw_component(&right));
        let diff = diff_scenes(
            &SceneFile {
                entities: vec![before],
                ..SceneFile::default()
            },
            &SceneFile {
                entities: vec![after],
                ..SceneFile::default()
            },
        );
        assert!(diff.truncated);
        let fields = diff.value["changed"][0]["components"][0]["fields"]
            .as_array()
            .expect("fields");
        assert_eq!(fields.len(), 50);
    }

    #[test]
    fn staged_preview_prunes_shots_to_the_newest_sixteen() {
        let dir = regia_test_utils::unique_temp_dir("staged-preview-prune");
        std::fs::create_dir_all(&dir).expect("dir");
        for index in 0..20u64 {
            let path = dir.join(format!("preview-{index}-before.png"));
            let file = std::fs::File::create(&path).expect("file");
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(index))
                .expect("mtime");
        }
        prune_preview_dir(&dir);
        let mut left: Vec<String> = std::fs::read_dir(&dir)
            .expect("read")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left.len(), 16);
        assert!(
            !left
                .iter()
                .any(|name| name.starts_with("preview-0-") || name.starts_with("preview-3-"))
        );
        assert!(left.iter().any(|name| name.starts_with("preview-19-")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn call_raw(h: &mut Harness, params: Value) -> Result<Value, regia_agent::protocol::RpcError> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let (reply, answer) = crossbeam_channel::bounded(1);
        tx.send(regia_agent::server::Inbound {
            request: Request {
                jsonrpc: "2.0".into(),
                id: Some(json!(1)),
                method: "editor.agent_sessions".into(),
                params,
            },
            reply,
        })
        .expect("request");
        h.app.world_mut().insert_resource(regia_agent::AgentInbox(rx));
        h.app.update();
        let Response { result, error, .. } = answer.try_recv().expect("answered");
        match error {
            Some(error) => Err(error),
            None => Ok(result.expect("result")),
        }
    }

    fn code_of(err: &regia_agent::protocol::RpcError) -> Option<&str> {
        err.data.as_ref().and_then(|data| data["code"].as_str())
    }

    fn project_root(world: &World) -> PathBuf {
        world
            .resource::<crate::agent_ext::EditorProject>()
            .root
            .clone()
            .expect("project")
    }

    fn audit_bytes(root: &Path) -> Vec<u8> {
        std::fs::read(root.join(".regia/agent/audit.jsonl")).unwrap_or_default()
    }

    fn undo_fingerprint(world: &World) -> String {
        // `last_state` and the process-wide entry counter may advance. The observable
        // history, revision, depths, state id, dirty flag, seal and audit mark do not.
        let Some(stack) = world.get_resource::<UndoStack>() else {
            return "none".to_string();
        };
        json!({
            "history": stack.history(),
            "revision": stack.revision(),
            "undo": stack.undo_depth(),
            "redo": stack.redo_depth(),
            "state": stack.state_id(),
            "dirty": stack.is_dirty(),
            "sealed": stack.is_sealed(),
            "audit": stack.audit_entry_id(),
            "transaction": stack.transaction_label(),
        })
        .to_string()
    }

    fn selection_key(world: &World) -> (Vec<u64>, Option<u64>) {
        world
            .get_resource::<Selection>()
            .map(|selection| {
                (
                    selection
                        .entities()
                        .iter()
                        .map(|entity| entity.to_bits())
                        .collect(),
                    selection.primary().map(|entity| entity.to_bits()),
                )
            })
            .unwrap_or_default()
    }

    fn changelog_len(world: &World) -> usize {
        world
            .get_resource::<regia_agent::ChangeLog>()
            .map(|log| log.records.len())
            .unwrap_or(0)
    }

    fn reply_of(text: &str) -> Value {
        serde_json::from_str(text.trim_start_matches("reply:")).expect("reply json")
    }

    fn scrub(entity: &SceneEntity) -> (Option<String>, String, String, String) {
        let mut components = String::new();
        for (type_name, raw) in &entity.components {
            let mut text = raw.get_ron().to_string();
            let display = entity.guid.to_string();
            text = text.replace(&display, "GUID");
            text = text.replace(&entity.guid.0.to_string(), "GUID");
            components.push_str(type_name);
            components.push('=');
            components.push_str(&text);
            components.push(';');
        }
        let mut prefab = prefab_text(entity);
        prefab = prefab.replace(&entity.guid.to_string(), "GUID");
        prefab = prefab.replace(&entity.guid.0.to_string(), "GUID");
        (
            entity.name.clone(),
            entity.parent.map(|guid| guid.to_string()).unwrap_or_default(),
            components,
            prefab,
        )
    }

    fn scenes_match_except_new_guids(before: &SceneFile, preview_after: &SceneFile, approved: &SceneFile) {
        let prior: std::collections::BTreeSet<String> = before
            .entities
            .iter()
            .map(|entity| entity.guid.to_string())
            .collect();
        let mut preview_new = Vec::new();
        for entity in &preview_after.entities {
            let guid = entity.guid.to_string();
            if prior.contains(&guid) {
                let matched = approved
                    .entities
                    .iter()
                    .find(|candidate| candidate.guid == entity.guid)
                    .expect("pre-existing guid");
                assert_eq!(scrub(entity), scrub(matched), "pre-existing {guid}");
            } else {
                preview_new.push(entity);
            }
        }
        let approved_new: Vec<&SceneEntity> = approved
            .entities
            .iter()
            .filter(|entity| !prior.contains(&entity.guid.to_string()))
            .collect();
        assert_eq!(preview_new.len(), approved_new.len(), "new entity count");
        for entity in preview_new {
            let matches: Vec<&&SceneEntity> = approved_new
                .iter()
                .filter(|candidate| candidate.name == entity.name)
                .collect();
            assert_eq!(matches.len(), 1, "unique name {:?}", entity.name);
            assert_eq!(scrub(entity), scrub(matches[0]));
        }
    }

    /// A spawn and a transform are previewed. The scene text, undo fingerprint and
    /// audit log stay byte-equal, then approval matches the preview except new guids.
    #[test]
    fn staged_preview_shows_spawn_and_move_and_leaves_the_world_unchanged() {
        let mut h = Harness::new();
        let id = h.start(Mode::Act);
        let anchor = reply_of(&h.child_call(id, "editor.spawn", json!({"name": "Anchor"})));
        let bits = anchor["entity"].as_u64().expect("anchor id");
        h.call(json!({"action": "mode", "session": id, "mode": "propose"}));
        let spawned = reply_of(&h.child_call(id, "editor.spawn", json!({"name": "Preview crate"})));
        assert_eq!(spawned["staged"], true, "{spawned}");
        let moved = reply_of(&h.child_call(
            id,
            "editor.set_transform",
            json!({"entity": bits, "translation": [3, 0, 0]}),
        ));
        assert_eq!(moved["staged"], true, "{moved}");
        if let Some(entity) = regia_ecs::prelude::Entity::try_from_bits(bits) {
            h.app
                .world_mut()
                .resource_mut::<Selection>()
                .select(entity, crate::selection::SelectMode::Replace);
        }
        let listed = h.call(json!({"action": "list"}));
        let staged_ids: Vec<u64> = listed["sessions"][0]["staged"]
            .as_array()
            .expect("staged")
            .iter()
            .filter_map(|row| row["id"].as_u64())
            .collect();
        assert_eq!(staged_ids.len(), 2, "{listed}");
        let messages = listed["sessions"][0]["messages"].clone();
        let root = project_root(h.app.world());
        let scene_before = crate::agent_sessions::tests::scene(h.app.world_mut())
            .to_ron_string()
            .expect("scene");
        let undo_before = undo_fingerprint(h.app.world());
        let audit_before = audit_bytes(&root);
        let changes_before = changelog_len(h.app.world());
        let selection_before = selection_key(h.app.world());
        let depth = h
            .app
            .world()
            .get_resource::<UndoStack>()
            .map_or(0, UndoStack::undo_depth);

        let quiet = h.call(json!({"action": "staged_preview", "session": id}));
        assert_eq!(quiet["ok"], true, "{quiet}");
        assert!(quiet.get("error").is_none(), "{quiet}");
        assert!(quiet.get("failed_at").is_none(), "{quiet}");
        assert_eq!(
            quiet["diff"]["added"].as_array().map(Vec::len),
            Some(1),
            "{quiet}"
        );
        assert_eq!(
            quiet["diff"]["changed"].as_array().map(Vec::len),
            Some(1),
            "{quiet}"
        );
        assert_eq!(quiet["diff"]["truncated"], false, "{quiet}");
        assert!(quiet["screenshots"]["before"].is_null(), "{quiet}");
        assert!(quiet["screenshots"]["after"].is_null(), "{quiet}");
        assert!(quiet["elapsed_ms"].is_number(), "{quiet}");
        let changed_fields = &quiet["diff"]["changed"][0]["components"];
        assert!(
            changed_fields
                .as_array()
                .is_some_and(|rows| rows.iter().any(|row| row["fields"]
                    .as_array()
                    .is_some_and(|fields| fields.iter().any(|field| field["before"] != field["after"])))),
            "{changed_fields}"
        );
        assert_eq!(
            crate::agent_sessions::tests::scene(h.app.world_mut())
                .to_ron_string()
                .expect("scene"),
            scene_before
        );
        assert_eq!(undo_fingerprint(h.app.world()), undo_before);
        assert_eq!(audit_bytes(&root), audit_before);
        assert_eq!(changelog_len(h.app.world()), changes_before);
        assert_eq!(selection_key(h.app.world()), selection_before);
        assert_eq!(
            h.app
                .world()
                .get_resource::<UndoStack>()
                .map_or(0, UndoStack::undo_depth),
            depth
        );
        assert_eq!(
            crate::agent_sessions::tests::named(h.app.world_mut(), "Preview crate"),
            0
        );
        assert!(!h.app.world().contains_resource::<regia_render::RenderDevice>());

        let loud = h.call(json!({"action": "staged_preview", "session": id, "screenshots": true}));
        assert_eq!(loud["ok"], true, "{loud}");
        assert_eq!(loud["error"], "session_preview_no_viewport", "{loud}");
        assert_eq!(loud["diff"]["truncated"], false, "{loud}");
        assert_eq!(loud["diff"]["added"].as_array().map(Vec::len), Some(1), "{loud}");
        assert_eq!(
            loud["diff"]["changed"].as_array().map(Vec::len),
            Some(1),
            "{loud}"
        );
        assert!(loud["screenshots"]["before"].is_null() && loud["screenshots"]["after"].is_null());
        assert_eq!(
            crate::agent_sessions::tests::scene(h.app.world_mut())
                .to_ron_string()
                .expect("scene"),
            scene_before
        );
        assert_eq!(undo_fingerprint(h.app.world()), undo_before);
        assert_eq!(audit_bytes(&root), audit_before);
        assert_eq!(changelog_len(h.app.world()), changes_before);
        assert_eq!(selection_key(h.app.world()), selection_before);
        let listed_again = h.call(json!({"action": "list"}));
        assert_eq!(messages, listed_again["sessions"][0]["messages"]);
        let still: Vec<u64> = listed_again["sessions"][0]["staged"]
            .as_array()
            .expect("staged")
            .iter()
            .filter_map(|row| row["id"].as_u64())
            .collect();
        assert_eq!(still, staged_ids);
        // The list above is outside the preview, so it may append an audit line.
        // The preview errors below must not append another.
        let audit_after_list = audit_bytes(&root);

        let bad_items = call_raw(
            &mut h,
            json!({"action": "staged_preview", "session": id, "items": [999]}),
        )
        .expect_err("bad items");
        assert_eq!(code_of(&bad_items), Some("session_bad_staged"));
        assert_eq!(audit_bytes(&root), audit_after_list);

        let other = regia_test_utils::unique_temp_dir("staged-preview-other");
        std::fs::create_dir_all(&other).expect("other project");
        let saved = project_root(h.app.world());
        h.app
            .world_mut()
            .resource_mut::<crate::agent_ext::EditorProject>()
            .root = Some(other.clone());
        let other_err =
            call_raw(&mut h, json!({"action": "staged_preview", "session": id})).expect_err("other");
        assert_eq!(code_of(&other_err), Some("session_staged_other_project"));
        h.app
            .world_mut()
            .resource_mut::<crate::agent_ext::EditorProject>()
            .root = Some(saved);
        let _ = std::fs::remove_dir_all(&other);
        assert_eq!(audit_bytes(&root), audit_after_list);

        let preview_before = h.app.world().resource::<LastStagedPreview>().before.clone();
        let preview_after = h.app.world().resource::<LastStagedPreview>().after.clone();
        let approved = h.call(json!({"action": "staged", "session": id, "approve": true}));
        assert_eq!(approved["staged"].as_array().map(Vec::len), Some(0), "{approved}");
        assert_eq!(
            h.app
                .world()
                .get_resource::<UndoStack>()
                .map_or(0, UndoStack::undo_depth),
            depth + 1
        );
        let approved_scene = crate::agent_sessions::tests::scene(h.app.world_mut());
        scenes_match_except_new_guids(&preview_before, &preview_after, &approved_scene);
        assert_eq!(
            crate::agent_sessions::tests::named(h.app.world_mut(), "Preview crate"),
            1
        );
        assert_eq!(
            crate::agent_sessions::tests::named(h.app.world_mut(), "Anchor"),
            1
        );
    }

    #[test]
    fn staged_preview_a_failing_call_names_its_id_and_keeps_the_queue() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        assert!(
            h.child_call(id, "editor.spawn", json!({"name": "Kept"}))
                .contains("\"staged\":true")
        );
        let bad = reply_of(&h.child_call(id, "editor.spawn", json!({"name": "Bad", "parent": u64::MAX})));
        assert_eq!(bad["staged"], true, "{bad}");
        let bad_id = bad["staged_id"].as_u64().expect("staged id");
        let root = project_root(h.app.world());
        let scene_before = crate::agent_sessions::tests::scene(h.app.world_mut())
            .to_ron_string()
            .expect("scene");
        let undo_before = undo_fingerprint(h.app.world());
        let audit_before = audit_bytes(&root);
        let result = h.call(json!({"action": "staged_preview", "session": id, "screenshots": true}));
        assert_eq!(result["ok"], false, "{result}");
        assert_eq!(result["failed_at"], bad_id, "{result}");
        assert!(
            result["error"].as_str().is_some_and(|text| !text.is_empty()),
            "{result}"
        );
        assert_ne!(result["error"], "session_preview_no_viewport", "{result}");
        assert_eq!(
            result["diff"]["added"].as_array().map(Vec::len),
            Some(0),
            "{result}"
        );
        assert!(result["screenshots"]["after"].is_null(), "{result}");
        assert_eq!(
            crate::agent_sessions::tests::scene(h.app.world_mut())
                .to_ron_string()
                .expect("scene"),
            scene_before
        );
        assert_eq!(undo_fingerprint(h.app.world()), undo_before);
        assert_eq!(audit_bytes(&root), audit_before);
        let listed = h.call(json!({"action": "list"}));
        assert_eq!(
            listed["sessions"][0]["staged"].as_array().map(Vec::len),
            Some(2),
            "{listed}"
        );
    }

    #[test]
    fn staged_preview_refuses_while_a_transaction_is_open() {
        let mut h = Harness::new();
        let id = h.start(Mode::Propose);
        assert!(
            h.child_call(id, "editor.spawn", json!({"name": "Busy"}))
                .contains("\"staged\":true")
        );
        let scene_before = crate::agent_sessions::tests::scene(h.app.world_mut())
            .to_ron_string()
            .expect("scene");
        {
            let world = h.app.world_mut();
            let mut stack = world.remove_resource::<UndoStack>().unwrap_or_default();
            stack.transaction_begin("held").expect("begin");
            world.insert_resource(stack);
        }
        let err = call_raw(&mut h, json!({"action": "staged_preview", "session": id})).expect_err("busy");
        assert_eq!(code_of(&err), Some("session_staged_busy"));
        {
            let world = h.app.world_mut();
            let mut stack = world.remove_resource::<UndoStack>().unwrap_or_default();
            let _ = stack.transaction_abort(world);
            world.insert_resource(stack);
        }
        assert_eq!(
            crate::agent_sessions::tests::scene(h.app.world_mut())
                .to_ron_string()
                .expect("scene"),
            scene_before
        );
        let listed = h.call(json!({"action": "list"}));
        assert_eq!(
            listed["sessions"][0]["staged"].as_array().map(Vec::len),
            Some(1),
            "{listed}"
        );
    }

    #[test]
    #[ignore = "needs a Vulkan adapter; run on the card host"]
    fn staged_preview_captures_an_open_viewport() {
        let device = crate::render::headless_device().expect("device");
        let mut world = World::new();
        let root = regia_test_utils::unique_temp_dir("staged-preview-gpu");
        std::fs::create_dir_all(&root).expect("root");
        world.insert_resource(device);
        world.insert_resource(crate::views::ViewportLayout::default());
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        let bytes = capture_open_viewport(&mut world).expect("png");
        assert!(bytes.starts_with(b"\x89PNG"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
