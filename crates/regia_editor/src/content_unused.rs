// SPDX-License-Identifier: MPL-2.0
//! The Content Browser's Unused and Recently opened filters (`is:unused`, `is:recent`;
//! `book/agents/content-unused.md`, ADR-12785).
//!
//! **Unused** is the orphan validator's verdict (`orphaned_assets`,
//! [`regia_asset_pipeline::validators`]): an asset no path of references reaches from the
//! project's roots (scenes or the `config/validation.ron` root globs, top-level UI layouts, and the
//! assets the runtime loads by convention). [`UnusedAssets`] runs that validator alone, with the
//! project's rules, over the same set the asset panels validate ([`crate::asset_panels`]: the
//! cooked registry plus the UI layouts), on a worker thread: the UI thread only copies the
//! registry into a set, once per content-index generation. A project with no roots answers no
//! unused asset (the validator reports `not_validated`), never "everything".
//!
//! The Unused view offers **Delete unused…**: after a confirmation every listed asset and its
//! `.meta` go in one step on the undo stack ([`DeleteUnused`]); undo writes them all back.
//!
//! **Recently opened** is [`RecentAssets`]: the last [`RECENT_LIMIT`] assets opened from the
//! browser or through `editor.open_asset`, newest first, for the session.

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::asset_graph::AssetSet;
use regia_asset_pipeline::validation_rules::ValidationFile;
use regia_asset_pipeline::validators::{Outcome, RunSettings, Scope, Trigger, ValidatorRegistry};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::EditorCommand;
use crate::content_actions::DeletedFile;
use crate::viewport_agent::Handler;

/// The validator whose verdict is the Unused filter.
pub const ORPHAN_VALIDATOR: &str = "orphaned_assets";

/// How many recently opened assets the Recent filter keeps.
pub const RECENT_LIMIT: usize = 20;

/// The most assets one Delete unused removes (a larger list asks to narrow it first).
pub const DELETE_LIMIT: usize = 2_000;

/// What an Unused answer is valid for: the project, the content index's generation (files
/// added, removed or renamed) and the registry's load count (a cook).
type UnusedKey = (PathBuf, u64, u64);

/// What one orphan-validator run found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct UnusedRun {
    /// Unused assets as content-index paths (`assets/...`).
    paths: BTreeSet<String>,
    /// Assets the validator checked (pass or fail).
    checked: usize,
    /// Why nothing could be called unused (no roots, or rules that do not load).
    not_validated: Option<String>,
}

/// A running orphan-validator worker.
struct UnusedJob {
    key: UnusedKey,
    rx: Mutex<Receiver<UnusedRun>>,
}

impl std::fmt::Debug for UnusedJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnusedJob")
            .field("key", &self.key)
            .finish_non_exhaustive()
    }
}

/// The Unused filter's answer (an edit-world resource): the orphan validator's failing assets
/// for one (project, content-index generation), computed on a worker.
#[derive(Resource, Debug, Default)]
pub struct UnusedAssets {
    key: Option<UnusedKey>,
    run: UnusedRun,
    job: Option<UnusedJob>,
    /// Worker runs started since the editor started (a cost counter for tests and stats).
    pub runs: u64,
}

impl UnusedAssets {
    /// The unused assets of the last finished run (content-index paths, `assets/...`).
    #[must_use]
    pub fn paths(&self) -> &BTreeSet<String> {
        &self.run.paths
    }

    /// Whether a worker is running.
    #[must_use]
    pub fn pending(&self) -> bool {
        self.job.is_some()
    }

    /// Why the last run could call nothing unused, if it could not.
    #[must_use]
    pub fn not_validated(&self) -> Option<&str> {
        self.run.not_validated.as_deref()
    }

    /// Whether the last finished run is for `key`.
    fn current(&self, key: &UnusedKey) -> bool {
        self.key.as_ref() == Some(key)
    }

    fn drain(&mut self, block: bool) -> bool {
        let Some(job) = self.job.take() else {
            return false;
        };
        let message = match job.rx.lock() {
            Ok(rx) if block => rx.recv().map_err(|_| TryRecvError::Disconnected),
            Ok(rx) => rx.try_recv(),
            Err(_) => Err(TryRecvError::Disconnected),
        };
        match message {
            Ok(run) => {
                self.key = Some(job.key);
                self.run = run;
                true
            }
            Err(TryRecvError::Empty) => {
                self.job = Some(job);
                false
            }
            Err(TryRecvError::Disconnected) => {
                // The worker died: record an empty answer for this key so it is not retried
                // every frame; the next rescan tries again.
                self.key = Some(job.key);
                self.run = UnusedRun {
                    not_validated: Some("the orphan check stopped before it finished".to_string()),
                    ..UnusedRun::default()
                };
                true
            }
        }
    }
}

/// The content-index path of an asset-set path: set paths are project-relative (`assets/...`)
/// from the registry and relative to `assets/` for UI layouts. Sub-assets (`#`) have no file of
/// their own and map to nothing.
fn index_path(set_path: &str) -> Option<String> {
    if set_path.contains('#') {
        return None;
    }
    if set_path.starts_with("assets/") {
        Some(set_path.to_string())
    } else {
        Some(format!("assets/{set_path}"))
    }
}

/// Runs the orphan validator alone over `set` with `root`'s `config/validation.ron` (the same
/// rules, root globs and excludes the asset panels and `editor.asset_validate` use).
fn find_unused(root: &Path, set: AssetSet) -> UnusedRun {
    let _span = tracing::info_span!(target: "regia_editor", "content_unused_run").entered();
    let rules_path = root.join("config").join("validation.ron");
    let file = if rules_path.is_file() {
        let loaded = regia_agent::confined_fs::read_to_string(&rules_path)
            .map_err(|e| e.to_string())
            .and_then(|text| ValidationFile::from_ron(&text).map_err(|e| e.to_string()));
        match loaded {
            Ok(file) => file,
            Err(e) => {
                return UnusedRun {
                    not_validated: Some(format!("config/validation.ron: {e}")),
                    ..UnusedRun::default()
                };
            }
        }
    } else {
        ValidationFile::default()
    };
    let mut set = set.with_ui_layouts(&root.join("assets"));
    if !file.roots.is_empty() {
        set.apply_root_globs(&file.roots);
    }
    let settings = RunSettings {
        scope: Scope::Project,
        trigger: Trigger::Manual,
        max_assets: None,
        exclude: file.exclude.clone(),
        warnings_fail: false,
        only: Some(vec![ORPHAN_VALIDATOR.to_string()]),
    };
    let report = ValidatorRegistry::with_rules(&file).run_with(&set, &settings);
    let mut run = UnusedRun::default();
    let mut not_validated = 0;
    for row in &report.results {
        if row.validator != ORPHAN_VALIDATOR {
            continue;
        }
        match row.outcome {
            Outcome::Fail => {
                run.checked += 1;
                // A registry older than the files can name a deleted asset: only files are listed.
                if let Some(path) = index_path(&row.asset).filter(|p| root.join(p).is_file()) {
                    run.paths.insert(path);
                }
            }
            Outcome::NotValidated => not_validated += 1,
            _ => run.checked += 1,
        }
    }
    if run.checked == 0 && not_validated > 0 {
        run.not_validated = Some(
            "the project has no roots (no scene, no root globs in config/validation.ron): nothing is called unused"
                .to_string(),
        );
    }
    run
}

/// The key the Unused answer is valid for ([`UnusedKey`]).
fn unused_key(world: &World) -> Option<UnusedKey> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())?;
    let generation = world
        .get_resource::<crate::content_index::ContentIndex>()
        .map_or(0, |index| index.generation);
    let loads = world
        .get_resource::<regia_asset::registry::LoadedAssetRegistry>()
        .map_or(0, |loaded| loaded.loads);
    Some((root, generation, loads))
}

/// Keeps [`UnusedAssets`] current when `search` asks for `is:unused`: takes in a finished
/// worker's answer, and starts a worker when the answer is for another project or index
/// generation. With `block` (the agent) it waits for the answer. Returns whether the answer
/// changed. Does nothing for a search without `is:unused`, so other frames cost nothing.
pub fn sync_unused(world: &mut World, search: &str, block: bool) -> bool {
    if !search.contains("is:unused") {
        return false;
    }
    let Some(key) = unused_key(world) else {
        return false;
    };
    let mut unused = world.remove_resource::<UnusedAssets>().unwrap_or_default();
    let mut changed = unused.drain(false);
    let running_for_key = unused.job.as_ref().is_some_and(|job| job.key == key);
    if !unused.current(&key) && !running_for_key {
        // A worker for an older key is dropped: its answer would be stale.
        unused.job = None;
        // Copying the registry is cheap; the layout files are read on the worker.
        let set = world
            .get_resource::<regia_asset::registry::LoadedAssetRegistry>()
            .map_or_else(AssetSet::new, |loaded| AssetSet::from_registry(&loaded.registry));
        let (tx, rx) = mpsc::channel();
        let root = key.0.clone();
        let spawned = std::thread::Builder::new()
            .name("content-unused".to_string())
            .spawn(move || {
                // The receiver is gone when the key moved on; nothing to report then.
                let _ = tx.send(find_unused(&root, set));
            });
        unused.runs += 1;
        match spawned {
            Ok(_) => {
                unused.job = Some(UnusedJob {
                    key: key.clone(),
                    rx: Mutex::new(rx),
                });
            }
            Err(e) => {
                unused.key = Some(key.clone());
                unused.run = UnusedRun {
                    not_validated: Some(format!("cannot start the orphan check: {e}")),
                    ..UnusedRun::default()
                };
                changed = true;
            }
        }
    }
    if block {
        while unused.job.is_some() {
            changed |= unused.drain(true);
        }
    }
    world.insert_resource(unused);
    changed
}

/// The assets opened most recently, newest first (an edit-world resource; view state, kept for
/// the session).
#[derive(Resource, Debug, Default, Clone, PartialEq, Eq)]
pub struct RecentAssets {
    paths: VecDeque<String>,
}

impl RecentAssets {
    /// Records that `rel` (project-relative) was opened: it moves to the front, and the list keeps
    /// [`RECENT_LIMIT`] entries.
    pub fn note(&mut self, rel: &str) {
        let rel = rel.replace('\\', "/");
        if rel.is_empty() || rel.starts_with("builtin:") {
            return;
        }
        self.paths.retain(|p| *p != rel);
        self.paths.push_front(rel);
        self.paths.truncate(RECENT_LIMIT);
    }

    /// The recent assets, newest first.
    #[must_use]
    pub fn paths(&self) -> &VecDeque<String> {
        &self.paths
    }
}

/// Records an open of `rel` in [`RecentAssets`].
pub fn note_opened(world: &mut World, rel: &str) {
    world.get_resource_or_insert_with(RecentAssets::default).note(rel);
}

/// The undo entry of Delete unused: every deleted asset and its `.meta`, restored together.
/// File-only, so it never marks the level dirty.
pub struct DeleteUnused {
    files: Vec<DeletedFile>,
    applied: bool,
}

impl EditorCommand for DeleteUnused {
    fn apply(&mut self, world: &mut World) {
        if self.applied {
            return;
        }
        for file in &self.files {
            if let Err(e) = file.delete() {
                tracing::warn!(target: "regia_editor", "redo delete unused {}: {e}", file.full.display());
            }
        }
        self.applied = true;
        crate::content_index::invalidate(world);
        forget_unused(world);
    }

    fn revert(&mut self, world: &mut World) {
        if !self.applied {
            return;
        }
        for file in &self.files {
            if let Err(e) = file.restore() {
                tracing::warn!(target: "regia_editor", "undo delete unused {}: {e}", file.full.display());
            }
        }
        self.applied = false;
        crate::content_index::invalidate(world);
        forget_unused(world);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        format!("Delete {} unused assets", self.files.len())
    }
}

/// Why Delete unused did not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteUnusedError {
    /// `unused_*` protocol code (listed on `book/agents/content-unused.md`).
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

/// Deletes `paths` (content-index paths that the Unused filter lists) and their `.meta` files as
/// one undo step. Every file is read before any is deleted; a delete that fails puts back what
/// was already deleted and pushes nothing. Returns the deleted paths.
///
/// # Errors
///
/// `unused_no_project`, `unused_nothing` (an empty list), `unused_too_many` (over
/// [`DELETE_LIMIT`]), `unused_read_failed` or `unused_delete_failed`.
pub fn delete_unused(world: &mut World, paths: &[String]) -> Result<Vec<String>, DeleteUnusedError> {
    let _span = tracing::info_span!(target: "regia_editor", "content_delete_unused").entered();
    let error = |code, message: String| DeleteUnusedError { code, message };
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
        .ok_or_else(|| error("unused_no_project", "no project is open".to_string()))?;
    if paths.is_empty() {
        return Err(error("unused_nothing", "no unused asset to delete".to_string()));
    }
    if paths.len() > DELETE_LIMIT {
        return Err(error(
            "unused_too_many",
            format!(
                "{} unused assets is over the limit of {DELETE_LIMIT} for one delete: narrow the folder or the search",
                paths.len()
            ),
        ));
    }
    let mut files = Vec::with_capacity(paths.len());
    for rel in paths {
        if regia_core::project_path::check_relative(rel).is_err() || !rel.starts_with("assets/") {
            return Err(error(
                "unused_read_failed",
                format!("{rel:?} is not a path under assets/"),
            ));
        }
        let full = root.join(rel);
        let bytes = regia_agent::confined_fs::read(&full)
            .map_err(|e| error("unused_read_failed", format!("cannot read {rel}: {e}")))?;
        let meta = regia_agent::confined_fs::read(regia_asset::meta_path_for(&full)).ok();
        files.push(DeletedFile { full, bytes, meta });
    }
    for (done, file) in files.iter().enumerate() {
        if let Err(e) = file.delete() {
            for back in &files[..=done] {
                let _ = back.restore();
            }
            return Err(error(
                "unused_delete_failed",
                format!("cannot delete {}: {e} (every file put back)", file.full.display()),
            ));
        }
    }
    crate::content_actions::push_undo(world, DeleteUnused { files, applied: true });
    crate::content_index::invalidate(world);
    forget_unused(world);
    // Extension handlers and agent subscriptions hear each deleted asset (ADR-13288).
    for rel in paths {
        crate::extension::events::asset_deleted(world, rel);
    }
    Ok(paths.to_vec())
}

/// Drops the Unused answer and any worker so the next sync reads the files again: a delete or its
/// undo changes them before the content index rescans and moves the answer's key on.
fn forget_unused(world: &mut World) {
    if let Some(mut unused) = world.get_resource_mut::<UnusedAssets>() {
        unused.key = None;
        unused.job = None;
    }
}

/// The Unused view's state in the Content Browser: the confirmation dialog's open flag (view
/// state, never on the undo stack).
#[derive(Resource, Debug, Default, Clone, PartialEq, Eq)]
pub struct DeleteUnusedDialog {
    /// The paths the dialog asks about; `None` when it is closed.
    pub paths: Option<Vec<String>>,
    /// The last delete's result line for the status bar.
    pub last: Option<String>,
}

/// The Unused view's bar above the list: the worker's progress, a project without roots, and
/// **Delete unused…** (the listed rows the orphan check calls unused) with its confirmation.
/// Draws nothing unless the `is:unused` filter is on.
pub fn unused_bar(
    ui: &mut egui::Ui,
    world: &mut World,
    search: &str,
    visible: &[crate::content_index::IndexedAsset],
) {
    if !search.contains("is:unused") {
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "content_unused_bar").entered();
    let (pending, reason) = world.get_resource::<UnusedAssets>().map_or((true, None), |u| {
        (u.pending(), u.not_validated().map(str::to_owned))
    });
    // Only listed rows the orphan check calls unused (another `is:` chip widens the list).
    let unused_rows = |world: &World| -> Vec<String> {
        world.get_resource::<UnusedAssets>().map_or_else(Vec::new, |u| {
            visible
                .iter()
                .filter(|(rel, _)| u.paths().contains(rel))
                .map(|(rel, _)| rel.clone())
                .collect()
        })
    };
    let count = world.get_resource::<UnusedAssets>().map_or(0, |u| {
        visible.iter().filter(|(rel, _)| u.paths().contains(rel)).count()
    });
    ui.horizontal_wrapped(|ui| {
        if pending {
            // The house indicator: it waits out the loading delay, honors reduced motion and
            // schedules its own repaints.
            let checking = tr!("ed-content-unused-checking", "Finding unused assets…");
            crate::brand_motion::working(ui, "content_unused", Some(&*checking));
        } else if let Some(reason) = reason {
            ui.weak(tr!(
                "ed-content-unused-not-validated",
                "No unused assets: { $reason }",
                reason = reason
            ));
        } else {
            let button = ui
                .add_enabled(
                    count > 0,
                    egui::Button::new(tr!(
                        "ed-content-unused-delete",
                        "Delete unused… ({ $count })",
                        count = count
                    )),
                )
                .on_hover_text(tr!(
                    "ed-content-unused-delete-hover",
                    "Deletes the unused assets listed here and their .meta files in one step; Undo puts them back."
                ));
            if button.clicked() {
                let paths = unused_rows(world);
                world
                    .get_resource_or_insert_with(DeleteUnusedDialog::default)
                    .paths = Some(paths);
            }
        }
        if let Some(line) = world.get_resource::<DeleteUnusedDialog>().and_then(|d| d.last.clone()) {
            ui.weak(line);
        }
    });
    delete_dialog(ui.ctx(), world);
}

/// The confirmation of Delete unused.
fn delete_dialog(ctx: &egui::Context, world: &mut World) {
    let Some(paths) = world
        .get_resource::<DeleteUnusedDialog>()
        .and_then(|d| d.paths.clone())
    else {
        return;
    };
    let mut close = false;
    let mut confirmed = false;
    crate::dialog_chrome::dialog(tr!("ed-content-unused-confirm-title", "Delete unused assets"))
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(tr!(
                "ed-content-unused-confirm-body",
                "Delete { $count } unused assets and their .meta files? Undo puts them back.",
                count = paths.len()
            ));
            egui::ScrollArea::vertical().max_height(160.0).show(ui, |ui| {
                for rel in paths.iter().take(50) {
                    ui.monospace(rel.as_str());
                }
                if paths.len() > 50 {
                    ui.weak(tr!(
                        "ed-content-unused-confirm-more",
                        "…and { $count } more",
                        count = paths.len() - 50
                    ));
                }
            });
            crate::dialog_chrome::footer(ui, |ui| {
                if crate::dialog_chrome::danger(ui, &tr!("ed-content-unused-confirm-delete", "Delete"))
                    .clicked()
                {
                    confirmed = true;
                }
                if crate::dialog_chrome::secondary(ui, &tr!("ed-content-unused-confirm-cancel", "Cancel"))
                    .clicked()
                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                {
                    close = true;
                }
            });
        });
    if confirmed {
        let line = match delete_unused(world, &paths) {
            Ok(done) => tr!(
                "ed-content-unused-deleted",
                "Deleted { $count } unused assets (Undo puts them back)",
                count = done.len()
            ),
            Err(e) => e.message,
        };
        let mut dialog = world.get_resource_or_insert_with(DeleteUnusedDialog::default);
        dialog.paths = None;
        dialog.last = Some(line);
    } else if close {
        world
            .get_resource_or_insert_with(DeleteUnusedDialog::default)
            .paths = None;
    }
}

fn unused_error(e: &DeleteUnusedError) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        e.code,
        e.message.clone(),
        "see book/agents/content-unused.md",
    )
}

/// The current unused list (waiting for the worker), as content-index paths under `folder`.
fn unused_now(world: &mut World, folder: &str) -> (Vec<String>, Option<String>) {
    sync_unused(world, "is:unused", true);
    let Some(unused) = world.get_resource::<UnusedAssets>() else {
        return (Vec::new(), None);
    };
    let prefix = format!("{}/", folder.trim_end_matches('/'));
    let paths = unused
        .paths()
        .iter()
        .filter(|p| folder.is_empty() || p.starts_with(&prefix))
        .cloned()
        .collect();
    (paths, unused.not_validated().map(str::to_owned))
}

/// `editor.content_unused { folder?, delete?, confirm? }`.
fn content_unused_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let folder = match params.get("folder") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(folder)) => folder.trim().replace('\\', "/"),
        Some(_) => return Err(RpcError::invalid_params("`folder` must be a string")),
    };
    let delete = match params.get("delete") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err(RpcError::invalid_params("`delete` must be a boolean")),
    };
    let confirm = match params.get("confirm") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err(RpcError::invalid_params("`confirm` must be a boolean")),
    };
    let (paths, not_validated) = unused_now(world, &folder);
    let runs = world.get_resource::<UnusedAssets>().map_or(0, |u| u.runs);
    let mut out = json!({
        "paths": paths,
        "count": paths.len(),
        "validator": ORPHAN_VALIDATOR,
        "not_validated": not_validated,
        "runs": runs,
    });
    if delete {
        if !confirm {
            out["needs_confirmation"] = json!(true);
            out["deleted"] = json!([]);
            return Ok(out);
        }
        let deleted = delete_unused(world, &paths).map_err(|e| unused_error(&e))?;
        out["deleted"] = json!(deleted);
        out["undo"] = json!(format!("Delete {} unused assets", deleted.len()));
    }
    Ok(out)
}

/// `editor.content_recent {}`.
fn content_recent_method(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let paths: Vec<String> = world
        .get_resource::<RecentAssets>()
        .map(|recent| recent.paths().iter().cloned().collect())
        .unwrap_or_default();
    Ok(json!({ "paths": paths, "limit": RECENT_LIMIT }))
}

/// The agent methods of this module (`book/agents/content-unused.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.content_unused",
                tool: "content_unused",
                description: "The Content Browser's Unused filter (is:unused): the assets the orphan validator \
                    (orphaned_assets) finds unreachable from the project's roots, with the project's \
                    config/validation.ron. Waits for the worker. `delete: true` deletes them and their .meta \
                    files in one undo step, and only with `confirm: true` (otherwise it answers \
                    needs_confirmation).",
                params: &[
                    ParamSchema {
                        name: "folder",
                        kind: "string",
                        required: false,
                        description: "Only assets under this folder (assets/...).",
                    },
                    ParamSchema {
                        name: "delete",
                        kind: "boolean",
                        required: false,
                        description: "Delete the listed assets (one undo step).",
                    },
                    ParamSchema {
                        name: "confirm",
                        kind: "boolean",
                        required: false,
                        description: "Confirms `delete`.",
                    },
                ],
                result: "{ paths, count, validator, not_validated, runs, needs_confirmation?, deleted?, undo? }",
                mutating: true,
                permission: Permission::Assets,
            },
            content_unused_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.content_recent",
                tool: "content_recent",
                description: "The Content Browser's Recently opened filter (is:recent): the last assets opened \
                    from the browser or through editor.open_asset this session, newest first.",
                params: &[],
                result: "{ paths, limit }",
                mutating: false,
                permission: Permission::Read,
            },
            content_recent_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_paths_cover_registry_and_layout_paths() {
        assert_eq!(index_path("assets/a.glb").as_deref(), Some("assets/a.glb"));
        assert_eq!(
            index_path("ui/hud.ui.ron").as_deref(),
            Some("assets/ui/hud.ui.ron")
        );
        assert_eq!(index_path("assets/a.glb#mesh/Body"), None);
    }

    #[test]
    fn recent_keeps_the_newest_unique_entries() {
        let mut recent = RecentAssets::default();
        for i in 0..(RECENT_LIMIT + 5) {
            recent.note(&format!("assets/{i}.ron"));
        }
        recent.note("assets/3.ron");
        recent.note("builtin:cube");
        recent.note("");
        assert_eq!(recent.paths().len(), RECENT_LIMIT);
        assert_eq!(recent.paths()[0], "assets/3.ron");
        assert_eq!(recent.paths()[1], format!("assets/{}.ron", RECENT_LIMIT + 4));
        assert_eq!(recent.paths().iter().filter(|p| *p == "assets/3.ron").count(), 1);
    }
}
