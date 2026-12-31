// SPDX-License-Identifier: MPL-2.0
//! What the editor does when it loses the GPU device (`docs/specs/19` § 7, ADR-16809).
//!
//! The editor's panels, viewports and previews all hold objects of one device, so a lost device
//! ends the session. [`guard`] runs a frame and reports the loss, whether the device callback
//! announced it or the renderer panicked on the dead device. [`handle_loss`] then writes every
//! document with unsaved edits into a new recovery folder, never over the originals, and decides
//! what follows: the runner starts the editor again on the same backend ([`Relaunch`]), or ends it
//! when a session started that way loses its device again within
//! [`regia_render::device_restart::RESTART_WINDOW`].
//!
//! The session that lost its device still ends in order. A device loss therefore never counts as
//! a failed start and changes no start-up preference. The backend travels to the next process in
//! its arguments ([`RESTART_FLAG`]) and holds for that process only.
//!
//! A recovery folder is `<user config folder>/recovery/<project>-<n>`. It is a project folder of
//! its own, with the documents at their project-relative paths, written through a guarded save
//! ([`crate::guarded_save`]). The editor never deletes one.
//!
//! Catching a renderer panic needs an unwinding build. In a `panic = "abort"` build only a loss
//! the device callback announces before the panic is handled.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_render::device_restart::{self, AfterLoss, RESTART_WINDOW};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::doc_autosave::{self, DocAutosaveRegistry, DocKey, DocSnapshot, SnapshotFn};
use crate::guarded_save::ProjectSession;
use crate::level_io::{self, OpenLevel};
use crate::notifications::{self, NotificationLevel, Notifications};
use crate::viewport_agent::Handler;

/// The argument that hands a [`LossEvent`] to the session started after a device loss.
pub const RESTART_FLAG: &str = "--after-device-loss";

/// The reason reported when the renderer panicked instead of the device callback announcing it.
pub const RENDERER_PANIC: &str = "renderer_panic";

/// The error code of `editor.gpu_loss_test` for a `kind` it does not know.
pub const GPU_LOSS_KIND_UNKNOWN: &str = "gpu_loss_kind_unknown";

/// The record inside a recovery folder.
const FOLDER_RECORD: &str = "device-loss.json";
/// The record of the newest loss, beside the recovery folders. Written even when nothing was dirty.
const LAST_RECORD: &str = "last-device-loss.json";
/// The notification source, which also routes the notification's action back here.
const NOTIFY_SOURCE: &str = "gpu recovery";
/// The action that opens the recovery folder in the file manager.
const OPEN_FOLDER: &str = "open_recovery_folder";
/// How long the exit waits for autosave writes already queued.
const FLUSH_BOUND: Duration = Duration::from_secs(10);
/// The most recovery folders `editor.gpu_recovery` lists.
const LISTED_FOLDERS: usize = 50;

/// A lost device, as [`guard`] saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loss {
    /// `unknown` or `destroyed` from the device callback, or [`RENDERER_PANIC`].
    pub reason: String,
    /// The driver's or the panic's message.
    pub message: String,
}

/// One device loss and what the editor did about it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LossEvent {
    /// When, in milliseconds since the Unix epoch.
    pub at_unix_ms: u64,
    /// See [`Loss::reason`].
    pub reason: String,
    /// See [`Loss::message`].
    pub message: String,
    /// The backend of the lost device, when it was known.
    pub backend: Option<String>,
    /// `restart` or `exit`.
    pub action: String,
    /// The recovery folder; `None` when no document had unsaved edits.
    pub folder: Option<PathBuf>,
    /// The files written, relative to `folder`.
    pub saved: Vec<String>,
    /// The documents that could not be written, with why.
    pub failed: Vec<String>,
    /// Whether a later session has told the user about it.
    pub shown: bool,
}

/// The next session, for the runner to start once this one has ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relaunch {
    /// The loss that caused it.
    pub event: LossEvent,
    /// The project that was open.
    pub project: Option<PathBuf>,
}

impl Relaunch {
    /// The next process's arguments: `current` with the open project and the loss.
    #[must_use]
    pub fn arguments(&self, current: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
        let mut out = without_restart(current);
        if let Some(project) = &self.project {
            out = without_option(out, "--project");
            out.push("--project".into());
            out.push(project.into());
        }
        // The lists can be long. The next session reads them from the folder's record.
        let carried = LossEvent {
            saved: Vec::new(),
            failed: Vec::new(),
            ..self.event.clone()
        };
        match serde_json::to_string(&carried) {
            Ok(text) => {
                out.push(RESTART_FLAG.into());
                out.push(text.into());
            }
            Err(err) => {
                tracing::error!(target: "regia_editor", "the device loss is not passed on: {err}");
            }
        }
        out
    }
}

fn without_option(arguments: impl IntoIterator<Item = OsString>, option: &str) -> Vec<OsString> {
    let mut arguments = arguments.into_iter();
    let mut out = Vec::new();
    while let Some(argument) = arguments.next() {
        if argument == option {
            let _value = arguments.next();
        } else {
            out.push(argument);
        }
    }
    out
}

/// `arguments` without [`RESTART_FLAG`] and its value.
#[must_use]
pub fn without_restart(arguments: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    without_option(arguments, RESTART_FLAG)
}

/// Reads the value of [`RESTART_FLAG`] and keeps this process on the backend it names. Call it
/// before the first device. A value that does not parse starts a normal session.
#[must_use]
pub fn take_restart(value: Option<&str>) -> Option<LossEvent> {
    let event: LossEvent = match serde_json::from_str(value?) {
        Ok(event) => event,
        Err(err) => {
            tracing::warn!(target: "regia_editor", "{RESTART_FLAG} is ignored: {err}");
            return None;
        }
    };
    if let Some(backend) = event
        .backend
        .as_deref()
        .and_then(device_restart::backend_from_name)
    {
        device_restart::pin_backend(backend);
    }
    Some(event)
}

/// A device loss `editor.gpu_loss_test` asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rehearsal {
    /// Destroy the device.
    Loss,
    /// Panic the way wgpu does on a lost device.
    Panic,
}

/// This session's device-loss state.
#[derive(Resource, Debug)]
pub struct GpuRecovery {
    started: Instant,
    restarted: bool,
    backend: Option<String>,
    last: Option<LossEvent>,
    rehearsal: Option<Rehearsal>,
}

impl Default for GpuRecovery {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            restarted: false,
            backend: None,
            last: None,
            rehearsal: None,
        }
    }
}

/// Starts the session's device-loss state. `after` is what [`take_restart`] returned. Posts the
/// notification that names the recovery folder for a loss no session has shown yet.
pub fn begin(world: &mut World, after: Option<LossEvent>) {
    let root = recovery_root(world);
    let restarted = after.is_some();
    let event = match after {
        Some(mut event) => {
            if let Some(record) = event
                .folder
                .as_deref()
                .and_then(|folder| read_record(&folder.join(FOLDER_RECORD)))
            {
                event.saved = record.saved;
                event.failed = record.failed;
            }
            Some(event)
        }
        // The session that ended instead of restarting could not show its folder itself.
        None => read_record(&root.join(LAST_RECORD)).filter(|event| !event.shown),
    };
    if let Some(event) = &event {
        notify(world, event);
        let shown = LossEvent {
            shown: true,
            ..event.clone()
        };
        if let Err(err) = write_last(&root, &shown) {
            tracing::warn!(target: "regia_editor", "the device-loss record is not updated: {err}");
        }
    }
    world.insert_resource(GpuRecovery {
        restarted,
        last: event,
        ..GpuRecovery::default()
    });
}

/// Makes `device` the editor's own: its loss is reported to [`guard`], and its backend is the one a
/// restart keeps. The editor opens its device outside the render plugin, which installs these
/// hooks for a game.
pub fn adopt_device(world: &mut World, device: &regia_render::RenderDevice) {
    regia_render::gpu_health::install_device_hooks(&device.device);
    world.get_resource_or_insert_with(GpuRecovery::default).backend =
        Some(device_restart::backend_name(device.adapter.get_info().backend).to_owned());
}

fn notify(world: &mut World, event: &LossEvent) {
    let mut text = match &event.folder {
        Some(folder) => tr!(
            "ed-gpu-recovery-saved",
            "The graphics device was lost. Copies of the unsaved documents are in { $folder }",
            folder = folder.display().to_string()
        ),
        None => tr!(
            "ed-gpu-recovery-clean",
            "The graphics device was lost. No unsaved document was copied."
        ),
    };
    if !event.failed.is_empty() {
        text.push('\n');
        text.push_str(&tr!(
            "ed-gpu-recovery-failed",
            "Not saved: { $documents }",
            documents = event.failed.join("; ")
        ));
    }
    let level = if event.failed.is_empty() {
        NotificationLevel::Warning
    } else {
        NotificationLevel::Error
    };
    let id = notifications::post(world, level, NOTIFY_SOURCE, &text);
    if event.folder.is_some()
        && let Some(mut center) = world.get_resource_mut::<Notifications>()
    {
        center.add_action(id, OPEN_FOLDER, &tr!("ed-gpu-recovery-open", "Open folder"));
    }
}

/// Opens the recovery folder when the user pressed the notification's button. Once per frame.
pub fn serve_actions(world: &mut World) {
    let pressed = world
        .get_resource_mut::<Notifications>()
        .is_some_and(|mut center| !center.take_triggered(NOTIFY_SOURCE).is_empty());
    if pressed
        && let Some(folder) = world
            .get_resource::<GpuRecovery>()
            .and_then(|state| state.last.as_ref()?.folder.clone())
    {
        crate::screenshot::open_folder(&folder);
    }
}

fn announced_loss() -> Option<Loss> {
    regia_render::device_lost().then(|| {
        regia_render::gpu_health::device_lost_info().map_or_else(
            || Loss {
                reason: "unknown".to_owned(),
                message: String::new(),
            },
            |info| Loss {
                reason: info.reason.to_string(),
                message: info.message.to_string(),
            },
        )
    })
}

/// Runs `action`, one step of the editor that may draw, unless the device is already lost.
/// Returns the loss when the device is gone before or after it, or when it panicked because of
/// that. Any other panic continues.
pub fn guard(action: impl FnOnce()) -> Option<Loss> {
    if let Some(loss) = announced_loss() {
        return Some(loss);
    }
    match catch_unwind(AssertUnwindSafe(action)) {
        Ok(()) => announced_loss(),
        Err(payload) => {
            let text = device_restart::panic_message(payload.as_ref());
            let Some(message) = device_restart::lost_device_panic(&text, regia_render::device_lost()) else {
                resume_unwind(payload)
            };
            // Everything else that asks for the device state must see the loss from here on.
            regia_render::gpu_health::mark_device_lost("unknown", &message);
            Some(Loss {
                reason: RENDERER_PANIC.to_owned(),
                message,
            })
        }
    }
}

/// Carries out a loss `editor.gpu_loss_test` asked for. The runner calls it inside [`guard`],
/// before it draws.
///
/// # Panics
/// When the rehearsal is a renderer panic: that is the event under test.
pub fn run_rehearsal(world: &mut World, device: Option<&regia_render::RenderDevice>) {
    let Some(rehearsal) = world
        .get_resource_mut::<GpuRecovery>()
        .and_then(|mut state| state.rehearsal.take())
    else {
        return;
    };
    match rehearsal {
        Rehearsal::Loss => {
            if let Some(device) = device {
                // `destroy` unmaps the device's buffers at once, which a driver reset does not. A
                // warm thread filling a mapped staging buffer would then write to freed memory.
                crate::play_warm::wait_idle();
                device.device.destroy();
                // The device-lost callback runs inside this poll. The poll's own error says the
                // same thing.
                let _ = device.wait_idle();
            }
        }
        Rehearsal::Panic => panic!("called `Result::unwrap()` on an `Err` value: Lost"),
    }
}

/// Saves the unsaved documents and records the loss. `shell_documents` are the unsaved documents
/// the windowed shell holds outside the world. The returned event's `action` says what the runner
/// does next; [`relaunch`] has the arguments for a restart.
pub fn handle_loss(world: &mut World, loss: &Loss, shell_documents: Vec<DocSnapshot>) -> LossEvent {
    let _span = tracing::info_span!(target: "regia_editor", "gpu_loss_recovery").entered();
    let (action, backend) = {
        let state = world.get_resource_or_insert_with(GpuRecovery::default);
        (
            device_restart::after_loss(state.restarted, state.started.elapsed()),
            state.backend.clone(),
        )
    };
    tracing::error!(
        target: "regia_editor",
        "the GPU device was lost ({}): {}; saving the open documents, then {}",
        loss.reason, loss.message, action.name()
    );
    let root = recovery_root(world);
    let mut event = LossEvent {
        at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX)),
        reason: loss.reason.clone(),
        message: loss.message.clone(),
        backend,
        action: action.name().to_owned(),
        ..LossEvent::default()
    };
    save_documents(world, &root, shell_documents, &mut event);
    if let Some(folder) = &event.folder {
        tracing::warn!(target: "regia_editor", "unsaved documents are in {}", folder.display());
        if let Err(err) = record_text(&event)
            .and_then(|text| crate::atomic_write::write_atomic(&folder.join(FOLDER_RECORD), text.as_bytes()))
        {
            tracing::error!(target: "regia_editor", "the recovery folder has no record: {err}");
        }
    }
    for failed in &event.failed {
        tracing::error!(target: "regia_editor", "not saved after the device loss: {failed}");
    }
    if let Err(err) = write_last(&root, &event) {
        tracing::error!(target: "regia_editor", "the device loss is not recorded: {err}");
    }
    world.get_resource_or_insert_with(GpuRecovery::default).last = Some(event.clone());
    event
}

/// The session to start after `event`, or `None` when the editor ends.
#[must_use]
pub fn relaunch(world: &World, event: &LossEvent) -> Option<Relaunch> {
    (event.action == AfterLoss::Restart.name()).then(|| Relaunch {
        event: event.clone(),
        project: crate::mesh_source::project_root(world),
    })
}

// ---------------------------------------------------------------------------------------------
// The recovery folder.

/// The folder holding the recovery folders: in the per-user settings folder, or in the system's
/// temporary folder when there is none. Unsaved work is kept there rather than dropped; it is no
/// settings file, which would not be written in that case (ADR-16830).
#[must_use]
pub fn recovery_root(world: &World) -> PathBuf {
    world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .and_then(|paths| paths.dir.clone())
        .or_else(|| crate::editor_prefs::user_config_dir().ok())
        .unwrap_or_else(|| std::env::temp_dir().join("regia"))
        .join("recovery")
}

fn record_text(event: &LossEvent) -> Result<String, String> {
    serde_json::to_string_pretty(event).map_err(|err| err.to_string())
}

fn write_last(root: &Path, event: &LossEvent) -> Result<(), String> {
    std::fs::create_dir_all(root).map_err(|err| format!("{}: {err}", root.display()))?;
    crate::guarded_save::write_user_state(&root.join(LAST_RECORD), record_text(event)?.as_bytes())
}

fn read_record(path: &Path) -> Option<LossEvent> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text)
        .inspect_err(|err| tracing::warn!(target: "regia_editor", "{}: {err}", path.display()))
        .ok()
}

/// `text` as one file name: ASCII letters, digits, `.`, `_` and `-`, not starting with a dot.
fn file_name(text: &str) -> String {
    let name: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let name = name.trim_matches(|c| c == '.' || c == '-');
    if name.is_empty() {
        "untitled".to_owned()
    } else {
        name.to_owned()
    }
}

/// Creates the first free `<name>-<n>` under `root`, so no earlier recovery is written over.
fn create_folder(root: &Path, name: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(root).map_err(|err| format!("{}: {err}", root.display()))?;
    for n in 1..=u32::MAX {
        let folder = root.join(format!("{name}-{n}"));
        match std::fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(format!("{}: {err}", folder.display())),
        }
    }
    Err(format!("{}: every recovery folder name is taken", root.display()))
}

/// Runs `action`, turning a panic into an error: one broken document must not lose the others.
fn isolated<T>(action: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(action))
        .unwrap_or_else(|payload| Err(device_restart::panic_message(payload.as_ref())))
}

struct Folder {
    path: PathBuf,
    /// The guarded save of the folder. `None` when it could not open: the files are then written
    /// one by one.
    session: Option<ProjectSession>,
    saved: BTreeSet<String>,
}

impl Folder {
    fn create(root: &Path, project: Option<&Path>) -> Result<Self, String> {
        let name = project.and_then(Path::file_name).map_or_else(
            || "untitled".to_owned(),
            |name| file_name(&name.to_string_lossy()),
        );
        let path = create_folder(root, &name)?;
        let session = manifest(&path, project, &name).and_then(|()| {
            ProjectSession::open(&path)
                .map_err(|err| err.to_string())
                .and_then(|session| match session.read_only() {
                    true => Err("the recovery folder is held by another session".to_owned()),
                    false => Ok(session),
                })
        });
        let session = session
            .inspect_err(
                |err| tracing::warn!(target: "regia_editor", "the recovery folder is written unguarded: {err}"),
            )
            .ok();
        Ok(Self {
            path,
            session,
            saved: BTreeSet::new(),
        })
    }

    fn publish(&mut self, changes: BTreeMap<String, Option<Vec<u8>>>) -> Result<(), String> {
        // A deletion has nothing to recover.
        let changes: BTreeMap<_, _> = changes.into_iter().filter(|(_, bytes)| bytes.is_some()).collect();
        if changes.is_empty() {
            return Ok(());
        }
        match &self.session {
            Some(session) => {
                session.save(&changes).map_err(|err| err.to_string())?;
            }
            None => {
                for (key, bytes) in &changes {
                    let path = self.path.join(key);
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|err| format!("{}: {err}", parent.display()))?;
                    }
                    crate::atomic_write::write_atomic(&path, bytes.as_deref().unwrap_or_default())?;
                }
            }
        }
        self.saved.extend(changes.into_keys());
        Ok(())
    }

    fn put(&mut self, key: String, bytes: Vec<u8>) -> Result<(), String> {
        self.publish(BTreeMap::from([(key, Some(bytes))]))
    }
}

/// Gives the recovery folder the project's manifest, which makes it a project of its own.
fn manifest(folder: &Path, project: Option<&Path>, name: &str) -> Result<(), String> {
    let bytes = match project.and_then(regia_core::brand::project_manifest) {
        Some(path) => std::fs::read(&path).map_err(|err| format!("{}: {err}", path.display()))?,
        None => format!("[project]\nname = \"{name}\"\n").into_bytes(),
    };
    crate::atomic_write::write_atomic(&folder.join(regia_core::brand::MANIFEST_FILE), &bytes)
}

/// Where `path` goes in the recovery folder: its place in the project, when it has one.
fn project_key(project: Option<&Path>, path: &Path) -> Option<String> {
    let relative = crate::path_norm::strip_prefix_fold(project?, path, crate::path_norm::FOLD_CASE)?;
    let key = relative.to_str()?.replace(std::path::MAIN_SEPARATOR, "/");
    regia_core::project_save_format::check_key(&key).ok()?;
    Some(key)
}

fn document_key(project: Option<&Path>, key: &DocKey, taken: &BTreeSet<String>) -> String {
    key.original
        .as_deref()
        .and_then(|path| project_key(project, path))
        // Two editors can hold different edits of one file. Both are kept.
        .filter(|name| !taken.contains(name))
        .unwrap_or_else(|| format!("documents/{}-{}", key.id(), file_name(&key.label)))
}

fn save_documents(world: &mut World, root: &Path, shell_documents: Vec<DocSnapshot>, event: &mut LossEvent) {
    let project = crate::mesh_source::project_root(world);
    // The editors register at the first autosave tick, which a loss can come before.
    doc_autosave::install(world);
    if let Err(err) = isolated(|| {
        doc_autosave::prepare_snapshots(world);
        Ok(())
    }) {
        event.failed.push(format!("preparing the open documents: {err}"));
    }
    let mut documents = document_snapshots(world, &mut event.failed);
    let kept = documents.clone();
    documents.extend(shell_documents);

    let rows = isolated(|| Ok(crate::save_all_dialog::dirty_documents(world))).unwrap_or_else(|err| {
        event.failed.push(format!("listing the open documents: {err}"));
        Vec::new()
    });
    let extensions = rows
        .iter()
        .any(|row| row.id.starts_with(crate::save_all_dialog::EXTENSION_PREFIX));
    let level = extensions || rows.iter().any(|row| row.id == crate::save_all_dialog::LEVEL_ID);
    let have: BTreeSet<String> = documents.iter().map(|doc| doc.key.id()).collect();
    for row in &rows {
        let elsewhere = row.id == crate::save_all_dialog::LEVEL_ID
            || row.id.starts_with(crate::save_all_dialog::EXTENSION_PREFIX)
            || row.id.starts_with("shell:");
        if !elsewhere && !have.contains(&row.id) {
            event
                .failed
                .push(format!("{} {}: its editor gave no copy", row.kind, row.label));
        }
    }
    if !level && documents.is_empty() {
        return;
    }

    let mut folder = match Folder::create(root, project.as_deref()) {
        Ok(folder) => folder,
        Err(err) => {
            event.failed.push(format!("the recovery folder: {err}"));
            keep_for_next_launch(world, project.as_deref(), &kept);
            return;
        }
    };
    // The snapshots are in memory already, so they go first; the level still has to be read.
    for document in documents {
        let key = document_key(project.as_deref(), &document.key, &folder.saved);
        if let Err(err) = isolated(|| folder.put(key, document.bytes)) {
            event
                .failed
                .push(format!("{} {}: {err}", document.key.kind, document.key.label));
        }
    }
    if level {
        save_level(world, project.as_deref(), &mut folder, &mut event.failed);
    }
    event.folder = Some(folder.path.clone());
    event.saved = folder
        .saved
        .iter()
        .filter(|key| !regia_core::project_save_format::is_cooked_payload(key))
        .cloned()
        .collect();
    keep_for_next_launch(world, project.as_deref(), &kept);
}

fn document_snapshots(world: &World, failed: &mut Vec<String>) -> Vec<DocSnapshot> {
    let Some(registry) = world.get_resource::<DocAutosaveRegistry>() else {
        return Vec::new();
    };
    let sources: Vec<(&'static str, SnapshotFn)> = registry
        .providers()
        .iter()
        .map(|provider| (provider.kind, provider.snapshot))
        .chain(
            registry
                .retained()
                .iter()
                .map(|provider| (provider.kind, provider.snapshot)),
        )
        .collect();
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for (kind, snapshot) in sources {
        match isolated(|| Ok(snapshot(world))) {
            Ok(documents) => out.extend(documents.into_iter().filter(|doc| seen.insert(doc.key.id()))),
            Err(err) => failed.push(format!("{kind}: {err}")),
        }
    }
    out
}

/// Writes the open level as one whole file, and the files a level save writes beside it.
fn save_level(world: &mut World, project: Option<&Path>, folder: &mut Folder, failed: &mut Vec<String>) {
    // While a prefab is edited the world holds the prefab, and the level is parked.
    if crate::prefab_edit::in_prefab_mode(world) {
        let parked = world
            .get_resource::<crate::prefab_edit::PrefabEditMode>()
            .and_then(crate::prefab_edit::PrefabEditMode::dirty_stashed_level);
        if let Some((open, level)) = parked {
            let key = level_key(project, open.path.as_deref());
            let saved = isolated(|| {
                let text = level.to_ron_string().map_err(|err| err.to_string())?;
                folder.put(single_file(&key), text.into_bytes())
            });
            if let Err(err) = saved {
                failed.push(format!("{key}: {err}"));
            }
        }
        return;
    }
    match isolated(|| Ok(crate::extension::document_hooks::flush_all(world))) {
        Ok(errors) => failed.extend(errors.into_iter().map(|(id, err)| format!("{id}: {err}"))),
        Err(err) => failed.push(format!("extension edits: {err}")),
    }
    let Some(open) = world.get_resource::<OpenLevel>().cloned() else {
        failed.push("the level: none is open".to_owned());
        return;
    };
    let key = level_key(project, open.path.as_deref());
    let session = world.get_resource::<ProjectSession>().cloned();
    let own_path = open.path.clone().or_else(|| project.map(|root| root.join(&key)));

    let variant = own_path
        .as_deref()
        .is_some_and(regia_scene::level_variant::is_level_variant_path);
    let written = isolated(|| match (&session, &own_path) {
        // A variant's file holds its differences from a base it finds beside it in the project,
        // so it is made for its own path and published here.
        (Some(session), Some(path)) if variant => {
            let ((), changes) = crate::guarded_save::collect(session, || {
                crate::level_variant::save_variant(world, &open, path)
            })?;
            folder.publish(changes)
        }
        _ => {
            let target = folder.path.join(&key);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).map_err(|err| format!("{}: {err}", parent.display()))?;
            }
            level_io::save_level_file(world, &open, &target)?;
            folder.saved.insert(key.clone());
            Ok(())
        }
    });
    if let Err(err) = written {
        failed.push(format!("{key}: {err}"));
    }

    let (Some(session), Some(path)) = (session, own_path) else {
        return;
    };
    let terrain = isolated(|| {
        let (_, changes) =
            crate::guarded_save::collect(&session, || crate::terrain_tool::save_terrain_files(world, &path))?;
        folder.publish(changes)
    });
    if let Err(err) = terrain {
        failed.push(format!("terrain: {err}"));
    }
    let map = isolated(|| {
        let (_, changes) = crate::guarded_save::collect(&session, || {
            crate::mode2d::stage_tilemap_copy(world).map_err(|err| err.to_string())
        })?;
        folder.publish(changes)
    });
    if let Err(err) = map {
        failed.push(format!("tile map: {err}"));
    }
}

fn level_key(project: Option<&Path>, path: Option<&Path>) -> String {
    let Some(path) = path else {
        return "assets/levels/untitled.level.ron".to_owned();
    };
    project_key(project, path).unwrap_or_else(|| {
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned());
        format!(
            "documents/{}",
            file_name(name.as_deref().unwrap_or("untitled.level.ron"))
        )
    })
}

/// The file for a level written as one text: a level folder's name with the file extension.
fn single_file(key: &str) -> String {
    key.strip_suffix(".level.d")
        .map_or_else(|| key.to_owned(), |stem| format!("{stem}.level.ron"))
}

/// Keeps the edits as autosaves too, so the next session offers to reopen them in place.
fn keep_for_next_launch(world: &mut World, project: Option<&Path>, documents: &[DocSnapshot]) {
    let Some(project) = project else {
        return;
    };
    if crate::guarded_save::is_read_only(world) {
        return;
    }
    let kept = isolated(|| {
        // A write already queued must not land after this one.
        doc_autosave::flush(world, FLUSH_BOUND);
        if !documents.is_empty() {
            doc_autosave::write_docs(project, documents)?;
        }
        if crate::prefab_edit::in_prefab_mode(world) {
            return Ok(());
        }
        // An autosave still on offer from an earlier session is not written over.
        let offered: Vec<PathBuf> = world
            .get_resource::<doc_autosave::RecoveryOffers>()
            .map(|offers| offers.levels.iter().map(|level| level.autosave.clone()).collect())
            .unwrap_or_default();
        match crate::autosave::autosave_unsaved_level_beside(world, project, &offered) {
            Some(Err(err)) => Err(err),
            _ => Ok(()),
        }
    });
    if let Err(err) = kept {
        tracing::error!(target: "regia_editor", "the autosave after the device loss failed: {err}");
    }
}

// ---------------------------------------------------------------------------------------------
// Agent methods.

const P_KIND: ParamSchema = ParamSchema {
    name: "kind",
    kind: "string",
    required: false,
    description: "`loss` destroys the device (default); `panic` panics as the renderer does on a lost device.",
};

/// `editor.gpu_recovery` and `editor.gpu_loss_test`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.gpu_recovery",
                tool: "gpu_recovery",
                description: "What the editor did about lost GPU devices: the last loss (reason, backend, action, \
                    recovery folder, files saved and not saved), whether this session was started after one, the \
                    backend it keeps, and the recovery folders on this machine, newest first.",
                params: &[],
                result: "{ last, restarted, backend, pinned_backend, restart_window_ms, root, folders: [{ path, event }] }",
                mutating: false,
                permission: Permission::Read,
            },
            gpu_recovery as Handler,
        ),
        (
            MethodSchema {
                name: "editor.gpu_loss_test",
                tool: "gpu_loss_test",
                description: "Rehearse a lost GPU device on the next frame: the editor saves every unsaved document \
                    into a recovery folder and starts again on the same backend, or ends when it was itself started \
                    that way within the restart window. The agent connection ends; reconnect after the new ready \
                    line. Without a device it answers editor_headless.",
                params: &[P_KIND],
                result: "{ scheduled, action }",
                mutating: true,
                permission: Permission::Play,
            },
            gpu_loss_test as Handler,
        ),
    ]
}

fn gpu_recovery(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let root = recovery_root(world);
    let mut folders: Vec<(PathBuf, LossEvent)> = std::fs::read_dir(&root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .map(|path| {
                    let event = read_record(&path.join(FOLDER_RECORD)).unwrap_or_default();
                    (path, event)
                })
                .collect()
        })
        .unwrap_or_default();
    folders.sort_by(|a, b| b.1.at_unix_ms.cmp(&a.1.at_unix_ms).then_with(|| b.0.cmp(&a.0)));
    folders.truncate(LISTED_FOLDERS);
    let state = world.get_resource::<GpuRecovery>();
    let last = state
        .and_then(|state| state.last.clone())
        .or_else(|| read_record(&root.join(LAST_RECORD)));
    Ok(json!({
        "last": last,
        "restarted": state.is_some_and(|state| state.restarted),
        "backend": state.and_then(|state| state.backend.clone()),
        "pinned_backend": device_restart::pinned_backend().map(device_restart::backend_name),
        "restart_window_ms": u64::try_from(RESTART_WINDOW.as_millis()).unwrap_or(u64::MAX),
        "root": root,
        "folders": folders
            .into_iter()
            .map(|(path, event)| json!({ "path": path, "event": event }))
            .collect::<Vec<_>>(),
    }))
}

fn gpu_loss_test(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let rehearsal = match params.get("kind").map(|kind| kind.as_str().unwrap_or_default()) {
        None | Some("loss") => Rehearsal::Loss,
        Some("panic") => Rehearsal::Panic,
        Some(other) => {
            return Err(RpcError::new(
                protocol::INVALID_PARAMS,
                GPU_LOSS_KIND_UNKNOWN,
                format!("unknown kind `{other}`"),
                "pass kind `loss` or `panic`",
            ));
        }
    };
    if let Some(err) = crate::headless::no_adapter_error(world) {
        return Err(err);
    }
    let mut state = world.get_resource_or_insert_with(GpuRecovery::default);
    state.rehearsal = Some(rehearsal);
    let action = device_restart::after_loss(state.restarted, state.started.elapsed());
    Ok(json!({ "scheduled": true, "action": action.name() }))
}

#[cfg(test)]
#[path = "gpu_recovery_tests.rs"]
mod tests;
