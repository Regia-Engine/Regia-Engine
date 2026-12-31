// SPDX-License-Identifier: MPL-2.0
//! Live asset reload in the editor (`docs/specs/12-assets.md` § 8, `docs/specs/19-editor.md`).
//!
//! Opening a project starts a [`LiveCooker`] on its `assets/` (plus the engine's WGSL directory in
//! a dev checkout). Each frame [`pump_asset_watch`] hands its results to the edit world and, while
//! play-in-editor runs, to the play world (the same [`ReloadMessage`]s, so cooked assets, shaders,
//! material graphs, VFX, UI layouts, audio and terrain files reload in both). The editor then
//! reacts to its own documents:
//!
//! - the open level changed on disk: reload it in place, keeping the editor camera; if the level
//!   has unsaved edits, ask first ([`PendingLevelReload`], the shell shows a prompt);
//! - a prefab changed: re-bake it and re-instantiate its live instances;
//! - the Utility AI editor's open `.utility.ron` / `.detutility.ron` changed: reload it when it has
//!   no unsaved edits, otherwise show its Reload / Keep mine / Save as prompt
//!   (`crate::utility_editor::on_file_changed`, ADR-8691).
//!
//! A [`MediaWatcher`] runs beside the cooker and keeps the project's media catalog up to date
//! (ADR-16868); media that went missing is told in a notification, never relinked.
//!
//! The status line shows the latest [`AssetWatchStatus`] entry ("reloaded X in 120 ms" /
//! "cook error in Y: …"); agents read the same through `assets.watch_status`. Agents answer the
//! changed-on-disk prompt with `editor.level_reload_resolve { choice }` ([`methods`], ADR-7747).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::mpsc::Receiver;
use std::time::Instant;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset::media_catalog::watch::{MediaWatchEvent, MediaWatcher};
use regia_asset::{
    AssetWatchStatus, ReloadMessage, SourceKind, WatchEntry, WatchOutcome, apply_reload_messages,
    display_path,
};
use regia_asset_pipeline::{LiveCooker, LiveCookerConfig};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::UndoStack;
use crate::level_io::{self, OpenLevel};
use crate::notifications::{NotificationLevel, Notifications};

/// Turns live asset reload on for projects opened in this world ([`crate::project::open_project`]
/// starts the watcher when present and enabled). The editor binary inserts it unless
/// `REGIA_ASSET_WATCH=0`; tests that open projects leave it out.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveAssetReload {
    /// Start a watcher when a project opens.
    pub enabled: bool,
}

impl LiveAssetReload {
    /// Enabled unless the `REGIA_ASSET_WATCH` environment variable is `0`.
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            enabled: regia_core::brand::env_var("REGIA_ASSET_WATCH").map_or(true, |v| v != "0"),
        }
    }
}

/// The editor's live cooker and its result channel (edit world resource).
#[derive(Resource)]
pub struct EditorAssetWatch {
    _cooker: LiveCooker,
    rx: Mutex<Receiver<ReloadMessage>>,
    /// `None` when its watcher did not start; the catalog is then only scanned on request.
    _media: Option<MediaWatcher>,
    media_rx: Mutex<Receiver<MediaWatchEvent>>,
    project_root: PathBuf,
}

/// The open level changed on disk while it had unsaved edits: waiting for the user's choice
/// ([`resolve_level_reload`]).
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct PendingLevelReload {
    /// The changed level file.
    pub path: PathBuf,
}

/// Starts watching `project_root` (replacing a previous watch). Status goes to
/// [`AssetWatchStatus`].
///
/// # Errors
///
/// The file watcher could not start; editing keeps working without live reload.
pub fn start_asset_watch(world: &mut World, project_root: &Path) -> Result<(), String> {
    world.remove_resource::<EditorAssetWatch>();
    let mut config = LiveCookerConfig::for_host(project_root.to_path_buf());
    if let Some(shaders) = regia_render::shader_reload::engine_shader_dir()
        && shaders.is_dir()
    {
        config.extra_roots.push(shaders);
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let cooker = LiveCooker::spawn(config, tx).map_err(|e| format!("asset watcher: {e}"))?;
    let mut status = world.get_resource_or_insert_with(AssetWatchStatus::default);
    status.watching = true;
    status.roots = cooker.roots().to_vec();
    status.debounce_ms = cooker.quiet().as_millis() as u64;
    tracing::info!(target: "regia_editor", roots = ?cooker.roots(), "live asset reload on");
    let (media_tx, media_rx) = std::sync::mpsc::channel();
    let media = MediaWatcher::spawn(project_root, media_tx)
        .inspect_err(|e| tracing::warn!(target: "regia_editor", "media catalog watcher: {e}"))
        .ok();
    world.insert_resource(EditorAssetWatch {
        _cooker: cooker,
        rx: Mutex::new(rx),
        _media: media,
        media_rx: Mutex::new(media_rx),
        project_root: project_root.to_path_buf(),
    });
    Ok(())
}

/// Delivers the live cooker's results to the edit world (and `play`, when PIE runs) and applies
/// the editor's own reactions. Returns how many messages were delivered. Call once per frame.
pub fn pump_asset_watch(edit: &mut World, play: Option<&mut World>) -> usize {
    // Fast iterate (ADR-10223): a newly running launch's baseline, a finished push's report.
    crate::fast_iterate::observe(edit);
    // Launched-game IDE code watch (spec 20 § 7.1, ADR-14453): debounced source saves and trigger file.
    crate::launch_code_watch::pump_launch_code_watch(edit);
    pump_media_watch(edit);
    let messages: Vec<ReloadMessage> = match edit.get_resource::<EditorAssetWatch>() {
        Some(watch) => match watch.rx.lock() {
            Ok(rx) => rx.try_iter().collect(),
            Err(_) => Vec::new(),
        },
        None => return 0,
    };
    if messages.is_empty() {
        return 0;
    }
    let count = messages.len();
    let changed: Vec<PathBuf> = messages
        .iter()
        .filter_map(|m| match m {
            ReloadMessage::Source(path) => Some(path.clone()),
            _ => None,
        })
        .collect();
    let cooked: Vec<PathBuf> = messages
        .iter()
        .filter_map(|m| match m {
            ReloadMessage::Status(entry) => Some(PathBuf::from(&entry.path)),
            _ => None,
        })
        .collect();
    // A standalone game the editor launched gets the same changes over `assets.push` (ADR-7836).
    crate::launch::forward_reloads(edit, &messages);
    if let Some(play) = play {
        apply_reload_messages(play, messages.clone());
    }
    apply_reload_messages(edit, messages);
    // The Content Browser re-lists only the folders that hold the changed files, and their
    // thumbnails are made again when the file's time or length changed (ADR-1329). Cooked
    // sources only report through their status entry (`assets/...`).
    let mut browsed = changed.clone();
    browsed.extend(cooked);
    crate::content_index::note_changed(edit, &browsed);
    crate::thumb_cache::note_changed(edit, &browsed);
    for path in changed {
        match SourceKind::of(&path) {
            SourceKind::Level => {
                // A change in a level directory arrives as the entity file that changed.
                let root = regia_scene::level_dir::containing_level_dir(&path);
                on_level_changed(edit, root.as_deref().unwrap_or(&path));
            }
            SourceKind::Prefab => on_prefab_changed(edit, &path),
            // The Utility AI editor's open `.utility.ron` / `.detutility.ron` (ADR-8691).
            SourceKind::GameplayData
                if crate::utility_editor::UtilityKind::of_path(&path.to_string_lossy()).is_some() =>
            {
                crate::utility_editor::on_file_changed(edit, &path);
            }
            _ => {}
        }
    }
    count
}

/// Posts a notification for each media scan that found new losses, and for a catalog that does not
/// load or save.
fn pump_media_watch(world: &mut World) {
    let events: Vec<MediaWatchEvent> = match world.get_resource::<EditorAssetWatch>() {
        Some(watch) => match watch.media_rx.lock() {
            Ok(rx) => rx.try_iter().collect(),
            Err(_) => return,
        },
        None => return,
    };
    for event in events {
        note_media_event(world, &event);
    }
}

fn note_media_event(world: &mut World, event: &MediaWatchEvent) {
    let (level, text) = match event {
        MediaWatchEvent::Scanned { report, .. } => match report.missing.as_slice() {
            [] => return,
            [one] => (
                NotificationLevel::Warning,
                format!("Missing media: {one}. assets.media_relink finds a moved file."),
            ),
            [first, rest @ ..] => (
                NotificationLevel::Warning,
                format!(
                    "Missing media: {first} and {} more. assets.media_relink finds moved files.",
                    rest.len()
                ),
            ),
        },
        MediaWatchEvent::Failed(error) => (NotificationLevel::Error, format!("Media catalog: {error}")),
    };
    world
        .get_resource_or_insert_with(Notifications::default)
        .post(level, "media_catalog", &text);
}

fn shown(world: &World, path: &Path) -> String {
    match world.get_resource::<EditorAssetWatch>() {
        Some(watch) => display_path(&watch.project_root, path),
        None => path.display().to_string(),
    }
}

fn record(world: &mut World, path: &Path, kind: SourceKind, started: Instant, outcome: WatchOutcome) {
    let entry = WatchEntry {
        path: shown(world, path),
        kind,
        millis: started.elapsed().as_millis() as u64,
        outcome,
    };
    let line = world
        .get_resource_or_insert_with(AssetWatchStatus::default)
        .record(entry);
    tracing::info!(target: "regia_editor", "{line}");
}

fn same_file(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// The open level's file changed: nothing to do when it matches the edit world (the editor's
/// own save), reload when there are no unsaved edits, otherwise ask. The watcher calls it for
/// every change event of a level file; it is public so a test can deliver one deterministically.
/// The edit world is compared with a running sequence preview lifted (the values the save
/// wrote), so a save made during a preview is still recognized as the editor's own.
///
/// A change of a level in the open level variant's base chain is a change of the open level too
/// (KI-ED-038): the variant resolves through it, so it reloads (or asks, with unsaved edits) and
/// its session re-reads the base.
pub fn on_level_changed(world: &mut World, path: &Path) {
    let Some(open) = world.get_resource::<OpenLevel>().cloned() else {
        return;
    };
    let Some(open_path) = open.path.clone() else {
        return;
    };
    if !same_file(&open_path, path) {
        if base_of_open_variant(world, path) {
            reload_or_ask(world, &open_path);
        }
        return;
    }
    let on_disk = regia_scene::level_dir::read_level_source(path)
        .ok()
        .and_then(|scene| {
            regia_scene::prelude::Level::from_scene_file(open.id, scene)
                .to_ron_string()
                .ok()
        });
    let in_editor = crate::seq_tracks::with_preview_lifted(world, |world| {
        crate::level_io::snapshot_saved_level(world, open.id)
    })
    .ok()
    .and_then(|level| {
        let mut scene = level.scene;
        scene.entities.sort_by_key(|e| e.guid);
        regia_scene::prelude::Level::from_scene_file(open.id, scene)
            .to_ron_string()
            .ok()
    });
    if on_disk.is_some() && on_disk == in_editor {
        return;
    }
    let dirty = world.get_resource::<UndoStack>().is_some_and(UndoStack::is_dirty);
    if dirty {
        tracing::info!(target: "regia_editor", "{} changed on disk; asking before discarding unsaved edits", path.display());
        world.insert_resource(PendingLevelReload {
            path: path.to_path_buf(),
        });
        return;
    }
    reload_level_keep_camera(world, path);
}

/// Whether `path` is a level in the base chain of the open level variant (its session's chain
/// past the variant itself).
fn base_of_open_variant(world: &World, path: &Path) -> bool {
    let Some(session) = world.get_resource::<crate::level_variant::LevelVariantSession>() else {
        return false;
    };
    let id = regia_framework::level_assets::level_id_of(path).0;
    session.chain.iter().skip(1).any(|step| *step == id)
}

/// Reloads the open level from `path`, or asks first when it has unsaved edits.
fn reload_or_ask(world: &mut World, path: &Path) {
    let dirty = world.get_resource::<UndoStack>().is_some_and(UndoStack::is_dirty);
    if dirty {
        tracing::info!(target: "regia_editor", "{} changed on disk; asking before discarding unsaved edits", path.display());
        world.insert_resource(PendingLevelReload {
            path: path.to_path_buf(),
        });
        return;
    }
    reload_level_keep_camera(world, path);
}

/// The user's answer to [`PendingLevelReload`]: `reload = true` discards the unsaved edits and
/// reloads from disk; `false` keeps the edits (the next save overwrites the file).
pub fn resolve_level_reload(world: &mut World, reload: bool) {
    let Some(pending) = world.remove_resource::<PendingLevelReload>() else {
        return;
    };
    if reload {
        reload_level_keep_camera(world, &pending.path);
    }
}

/// Re-opens `path` as the current level. The editor camera and view settings are resources, not
/// level content, so they stay; the selection and the undo history (whose entity ids die with the
/// old level) are cleared.
pub fn reload_level_keep_camera(world: &mut World, path: &Path) {
    let started = Instant::now();
    match level_io::open_level_file(world, path) {
        Ok(open) => {
            world.insert_resource(open);
            world.insert_resource(UndoStack::new());
            // A variant's session holds its resolved base: read it again (KI-ED-038).
            if regia_scene::level_variant::is_level_variant_path(path) {
                world.remove_resource::<crate::level_variant::LevelVariantSession>();
                if let Err(err) = crate::level_variant::ensure_session(world) {
                    tracing::warn!(target: "regia_editor", "{}: variant session: {}", path.display(), err.message);
                }
            }
            if let Some(mut selection) = world.get_resource_mut::<crate::selection::Selection>() {
                selection.clear();
            }
            record(world, path, SourceKind::Level, started, WatchOutcome::Reloaded);
        }
        Err(err) => record(world, path, SourceKind::Level, started, WatchOutcome::Error(err)),
    }
}

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// `editor.level_reload_resolve { choice? }`: the status bar's "Reload from disk" / "Keep mine"
/// prompt. `choice: "reload"` discards the unsaved edits and reloads the level from disk,
/// `"keep_mine"` keeps them (the next save overwrites the file); without `choice` it only reports
/// whether a prompt is pending.
fn level_reload_resolve(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    const HINT: &str = "editor.level_reload_resolve takes an optional choice: \"reload\" or \"keep_mine\"";
    let pending = world.get_resource::<PendingLevelReload>().cloned();
    let reload = match params.get("choice") {
        None | Some(Value::Null) => {
            return Ok(match &pending {
                Some(pending) => json!({ "pending": true, "path": shown(world, &pending.path) }),
                None => json!({ "pending": false }),
            });
        }
        Some(Value::String(choice)) if choice == "reload" => true,
        Some(Value::String(choice)) if choice == "keep_mine" => false,
        Some(other) => {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "bad_choice",
                format!("choice must be \"reload\" or \"keep_mine\", got {other}"),
                HINT,
            ));
        }
    };
    let Some(pending) = pending else {
        return Err(RpcError::new(
            INVALID_PARAMS,
            "no_pending_reload",
            "the open level has no changed-on-disk prompt waiting".to_string(),
            "the prompt appears when the open level's file changes on disk while it has unsaved edits; \
             call without choice to check",
        ));
    };
    let path = shown(world, &pending.path);
    resolve_level_reload(world, reload);
    // The reload's own status line ("reloaded X in N ms" or the open error); none for keep_mine.
    let last = reload
        .then(|| {
            world
                .get_resource::<AssetWatchStatus>()
                .and_then(|status| status.recent.back().map(WatchEntry::toast))
        })
        .flatten();
    Ok(json!({
        "choice": if reload { "reload" } else { "keep_mine" },
        "path": path,
        "reloaded": reload,
        "status": last,
    }))
}

/// The `editor.level_reload_resolve` method (ADR-7747).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.level_reload_resolve",
            tool: "editor_level_reload_resolve",
            description: "Answer the status bar's prompt that the open level changed on disk while it \
                has unsaved edits (the \"Reload from disk\" and \"Keep mine\" buttons): \
                choice \"reload\" discards the unsaved edits and reloads the level (the undo history \
                and selection are cleared, the editor camera stays); \"keep_mine\" keeps the edits \
                and the next save overwrites the file. Without choice it only reports whether a \
                prompt is pending. Errors: bad_choice, no_pending_reload.",
            params: &[ParamSchema {
                name: "choice",
                kind: "string",
                required: false,
                description: "\"reload\" or \"keep_mine\"; absent = report { pending, path? } only.",
            }],
            result: "{ pending, path? } without choice; { choice, path, reloaded, status } with one",
            mutating: true,
            permission: Permission::EditScene,
        },
        level_reload_resolve as Handler,
    )]
}

fn on_prefab_changed(world: &mut World, path: &Path) {
    let started = Instant::now();
    let outcome = match crate::prefab_edit::reload_prefab_file(world, path) {
        Ok(0) => return,
        Ok(_) => WatchOutcome::Reloaded,
        Err(err) => WatchOutcome::Error(err),
    };
    record(world, path, SourceKind::Prefab, started, outcome);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_media_loss_posts_one_warning_and_a_quiet_scan_none() {
        let mut world = World::new();
        let mut report = regia_asset::media_catalog::ScanReport::default();
        note_media_event(
            &mut world,
            &MediaWatchEvent::Scanned {
                report: report.clone(),
                missing: 3,
            },
        );
        assert!(world.get_resource::<Notifications>().is_none());
        report.missing = vec!["assets/a.png".into(), "assets/b.png".into()];
        note_media_event(&mut world, &MediaWatchEvent::Scanned { report, missing: 5 });
        let center = world.resource::<Notifications>();
        let note = center.history().next_back().expect("posted");
        assert_eq!(center.len(), 1);
        assert_eq!(note.level, NotificationLevel::Warning);
        assert!(note.text.contains("assets/a.png and 1 more"), "{}", note.text);
    }

    #[test]
    fn same_file_compares_through_symlinks_and_text() {
        let dir = std::env::temp_dir();
        assert!(same_file(&dir, &dir));
        assert!(
            same_file(&dir, &dir.join(".")),
            "different spellings of one directory are the same file"
        );
        assert!(!same_file(
            Path::new("/nonexistent/a"),
            Path::new("/nonexistent/b")
        ));
    }
}
