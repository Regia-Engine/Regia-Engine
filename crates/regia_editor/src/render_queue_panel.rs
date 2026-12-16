// SPDX-License-Identifier: MPL-2.0
//! Sequence ▸ Render Queue: batch sequence rendering panel, working-copy document state, global
//! undo integration, sequential in-process / separate-process execution, and agent protocol
//! surface (`docs/formats/render-queue-ron.md`, `book/agents/render-queue.md`, ADR-14896).
//!
//! Each enabled queue entry resolves through [`regia_agent::render_queue::resolve_entry_job`] and
//! runs through `regia_agent::render_out_host` (the same path as single-job Render movie and the
//! headless `regia render --queue` command), so frame counts and frame hashes are identical across
//! the panel, the CLI, and agents.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use regia_agent::protocol::{INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::render_job::{JobBinding, RenderJob};
use regia_agent::render_out_host;
use regia_agent::render_queue::{
    EntryResolveContext, MAX_QUEUE_ENTRIES, MAX_QUEUE_SIZE, OutputConflict, QUEUE_FORMATS,
    RENDER_QUEUE_FORMAT_VERSION, RenderQueue, RenderQueueEntry, RenderQueueOverrides, RenderQueueSource,
    resolve_entry_job, stem_name,
};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_framework::sequencer::Sequence;
use serde_json::{Value, json};

use crate::command::{CommandTouch, EditorCommand, UndoStack, downcast_to};
use crate::tasks::{BackgroundTasks, CancelToken, TaskRow};
use crate::viewport_agent::Handler;

/// Background-task id of an active Render Queue run (`editor.cancel_task { id: "render_queue" }`).
pub const RENDER_QUEUE_TASK: &str = "render_queue";
/// `events.read` event kind recorded on queue progress and completion.
pub const RENDER_QUEUE_EVENT: &str = "render_queue";
/// File suffix of saved render queue documents.
pub const RENDER_QUEUE_SUFFIX: &str = ".render_queue.ron";
/// Project-relative folder holding unsaved sequence snapshots for in-process queue runs.
const SNAPSHOT_DIR: &str = ".regia/render_queue";
/// Row height in points for the virtualized queue list.
const ROW_HEIGHT: f32 = 28.0;

/// Status of an individual job inside a [`RenderQueueRun`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueJobStatus {
    /// Entry was disabled when the run started.
    Disabled,
    /// Waiting its turn in list order.
    Queued,
    /// Currently rendering frames.
    Running,
    /// Finished writing every frame.
    Done,
    /// Failed to start or failed during rendering; later jobs still run.
    Failed,
    /// Cancelled before completion (either active job stopped at frame boundary or pending job).
    Cancelled,
}

impl QueueJobStatus {
    /// Lowercase protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Overall execution state of a [`RenderQueueRun`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueRunState {
    /// No active run.
    Idle,
    /// Running enabled jobs in order.
    Running,
    /// Every enabled job reached `Done` or `Failed`.
    Finished,
    /// Cancelled by the user or an agent before all jobs completed.
    Cancelled,
}

impl QueueRunState {
    /// Lowercase protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::Finished => "finished",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Runtime status record for one queue entry during or after a batch run.
#[derive(Clone, Debug)]
pub struct QueueJobRecord {
    /// Zero-based index into [`RenderQueue::entries`].
    pub index: usize,
    /// Display name of the entry.
    pub name: String,
    /// Source sequence or job path.
    pub source: String,
    /// Resolved output folder (project-relative).
    pub out: String,
    /// Current status of this job.
    pub status: QueueJobStatus,
    /// Frames delivered so far.
    pub frame: u64,
    /// Total frames planned for this job.
    pub frames: u64,
    /// Elapsed wall seconds while running (informational UI display).
    pub elapsed_s: f64,
    /// Estimated remaining seconds while running (informational UI display).
    pub eta_s: Option<f64>,
    /// Manifest path written by render-out once complete.
    pub manifest: Option<String>,
    /// Hex hash of the first delivered frame, once known.
    pub first_hash: Option<String>,
    /// Lowercase error code when [`QueueJobStatus::Failed`].
    pub error_code: Option<String>,
    /// Human-readable error message when [`QueueJobStatus::Failed`].
    pub error: Option<String>,
    /// Underlying `render.out_job` job id while active or after completion.
    pub render_job_id: Option<u64>,
    /// Temporary snapshot path for unsaved sequence edits (deleted when job ends).
    snapshot: Option<String>,
    /// Start instant for informational elapsed/ETA display.
    started_at: Option<Instant>,
}

impl QueueJobRecord {
    /// Serializes this job record to JSON for agent responses and events.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "index": self.index,
            "name": self.name,
            "source": self.source,
            "out": self.out,
            "status": self.status.name(),
            "frame": self.frame,
            "frames": self.frames,
            "elapsed_s": self.elapsed_s,
            "eta_s": self.eta_s,
            "manifest": self.manifest,
            "first_hash": self.first_hash,
            "error_code": self.error_code,
            "error": self.error,
            "render_job_id": self.render_job_id,
        })
    }
}

/// Active or completed batch run state.
#[derive(Clone, Debug)]
pub struct RenderQueueRun {
    /// Overall run state.
    pub state: QueueRunState,
    /// Snapshot of queue entries when the run started, so UI edits cannot corrupt indices mid-run.
    pub entries: Vec<RenderQueueEntry>,
    /// Per-entry execution records, aligned with `entries`.
    pub jobs: Vec<QueueJobRecord>,
    /// Index into `jobs` of the job currently executing in `render_out_host`.
    pub active_slot: Option<usize>,
    /// Whether `ShotPlayer` was playing when the queue started and should resume on finish.
    resume_shots: bool,
    /// Cancel token shared with [`BackgroundTasks`].
    cancel: CancelToken,
    /// Whether `render.out_cancel` was already dispatched for the active job.
    cancel_sent: bool,
    /// Whether the run was launched as a separate process.
    pub separate_process: bool,
    /// Command line recorded when launched in separate-process mode.
    pub process_command: Option<Vec<String>>,
    /// Last reported `(slot, frame)` pair for `events.read` deduplication.
    reported: Option<(Option<usize>, u64)>,
}

impl RenderQueueRun {
    /// Whether the queue is still executing jobs.
    #[must_use]
    pub fn running(&self) -> bool {
        self.state == QueueRunState::Running
    }

    /// Summary counts and failure entries of this run.
    #[must_use]
    pub fn summary_json(&self) -> Value {
        let mut done = 0usize;
        let mut failed = 0usize;
        let mut cancelled = 0usize;
        let mut disabled = 0usize;
        let mut queued = 0usize;
        let mut running = 0usize;
        let mut failures = Vec::new();
        for job in &self.jobs {
            match job.status {
                QueueJobStatus::Done => done += 1,
                QueueJobStatus::Failed => {
                    failed += 1;
                    failures.push(json!({
                        "index": job.index,
                        "name": job.name,
                        "error_code": job.error_code,
                        "error": job.error,
                    }));
                }
                QueueJobStatus::Cancelled => cancelled += 1,
                QueueJobStatus::Disabled => disabled += 1,
                QueueJobStatus::Queued => queued += 1,
                QueueJobStatus::Running => running += 1,
            }
        }
        json!({
            "done": done,
            "failed": failed,
            "cancelled": cancelled,
            "disabled": disabled,
            "queued": queued,
            "running": running,
            "failures": failures,
        })
    }
}

/// Editor resource holding the Render Queue panel's working copy, view state, and run status.
#[derive(Resource, Clone, Debug, Default)]
pub struct RenderQueueState {
    /// Working copy of the render queue (edited through global [`UndoStack`]).
    pub queue: RenderQueue,
    /// Project-relative path of the loaded or last-saved `.render_queue.ron`.
    pub path: Option<String>,
    /// Last saved snapshot (used to report dirty state without touching disk).
    pub saved: Option<RenderQueue>,
    /// Selected entry index (view state; off the undo stack).
    pub selected: Option<usize>,
    /// Whether "Render all" runs in a separate headless process (view state; off the undo stack).
    pub separate_process: bool,
    /// Load / save path input buffer (view state).
    pub path_input: String,
    /// Quick-add sequence or job path buffer (view state).
    pub add_path_input: String,
    /// Active or most recent queue run.
    pub run: Option<RenderQueueRun>,
    /// Most recent refusal or I/O message shown in the panel.
    pub last_error: Option<String>,
    /// Last output conflict list shown in the panel.
    pub last_conflicts: Vec<OutputConflict>,
}

impl RenderQueueState {
    /// Whether the working copy differs from the saved snapshot (or has entries with no saved file).
    #[must_use]
    pub fn is_dirty(&self) -> bool {
        match &self.saved {
            Some(saved) => saved != &self.queue,
            None => !self.queue.entries.is_empty(),
        }
    }

    /// Clamps `selected` to a valid entry index after edits.
    fn clamp_selection(&mut self) {
        if self.queue.entries.is_empty() {
            self.selected = None;
        } else if let Some(sel) = self.selected
            && sel >= self.queue.entries.len()
        {
            self.selected = Some(self.queue.entries.len() - 1);
        }
    }

    /// JSON state payload returned by `editor.render_queue_state`.
    #[must_use]
    pub fn state_json(&self) -> Value {
        let entries: Vec<Value> = self
            .queue
            .entries
            .iter()
            .enumerate()
            .map(|(idx, e)| entry_to_json(idx, e))
            .collect();
        let (run_state, jobs, summary, process_command) = match &self.run {
            Some(run) => (
                run.state.name(),
                run.jobs.iter().map(QueueJobRecord::to_json).collect::<Vec<_>>(),
                run.summary_json(),
                run.process_command.clone(),
            ),
            None => (
                QueueRunState::Idle.name(),
                Vec::new(),
                json!({ "done": 0, "failed": 0, "cancelled": 0, "disabled": 0, "queued": 0, "running": 0, "failures": [] }),
                None,
            ),
        };
        json!({
            "version": RENDER_QUEUE_FORMAT_VERSION,
            "task": RENDER_QUEUE_TASK,
            "path": self.path,
            "dirty": self.is_dirty(),
            "name": self.queue.name,
            "selected": self.selected,
            "separate_process": self.separate_process,
            "entries": entries,
            "run_state": run_state,
            "jobs": jobs,
            "summary": summary,
            "process_command": process_command,
            "last_error": self.last_error,
        })
    }
}

fn entry_to_json(index: usize, entry: &RenderQueueEntry) -> Value {
    json!({
        "index": index,
        "name": entry.display_name(),
        "enabled": entry.enabled,
        "source_kind": entry.source.kind_name(),
        "source": entry.source.path(),
        "level": entry.level,
        "overrides": {
            "out": entry.overrides.out,
            "path": entry.overrides.path,
            "format": entry.overrides.format,
            "start": entry.overrides.start,
            "end": entry.overrides.end,
            "width": entry.overrides.width,
            "height": entry.overrides.height,
            "fps": entry.overrides.fps,
            "bindings": entry.overrides.bindings.len(),
        }
    })
}

/// Refusal error with a lowercase protocol reason (`data.reason`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuePanelError {
    /// Lowercase ASCII error code documented on `book/agents/render-queue.md`.
    pub reason: &'static str,
    /// Human-readable error message.
    pub message: String,
    /// Extra structured error payload (e.g. `conflicts` or `unsaved`).
    pub extra: Option<Value>,
}

impl QueuePanelError {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            extra: None,
        }
    }

    fn with_extra(reason: &'static str, message: impl Into<String>, extra: Value) -> Self {
        Self {
            reason,
            message: message.into(),
            extra: Some(extra),
        }
    }

    /// Converts this refusal into an [`RpcError`].
    #[must_use]
    pub fn rpc(&self) -> RpcError {
        let (code, regia) = match self.reason {
            "render_queue_no_project" => (NOT_FOUND, "F0003"),
            _ => (INVALID_PARAMS, "F0002"),
        };
        let mut error = RpcError::new(
            code,
            regia,
            self.message.clone(),
            "see book/agents/render-queue.md",
        );
        if let Some(Value::Object(data)) = error.data.as_mut() {
            data.insert("reason".into(), Value::String(self.reason.to_string()));
            if let Some(Value::Object(extra)) = &self.extra {
                for (k, v) in extra {
                    data.insert(k.clone(), v.clone());
                }
            }
        }
        error
    }
}

/// One undoable edit to the Render Queue document on the editor's single global [`UndoStack`].
pub struct RenderQueueEdit {
    before: RenderQueue,
    after: RenderQueue,
    label: String,
    document: String,
    asset: Option<String>,
    coalesce_key: Option<u64>,
}

impl RenderQueueEdit {
    fn apply_queue(world: &mut World, queue: &RenderQueue) {
        let mut state = world.get_resource_or_insert_with(RenderQueueState::default);
        state.queue = queue.clone();
        state.clamp_selection();
    }
}

impl EditorCommand for RenderQueueEdit {
    fn apply(&mut self, world: &mut World) {
        Self::apply_queue(world, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::apply_queue(world, &self.before);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = downcast_to::<RenderQueueEdit>(next) else {
            return false;
        };
        if self.coalesce_key.is_some()
            && self.coalesce_key == next.coalesce_key
            && self.document == next.document
        {
            self.after = next.after.clone();
            true
        } else {
            false
        }
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch {
            document: self.document.clone(),
            entity: None,
            guid: None,
            asset: self.asset.clone(),
            property: None,
        }]
    }

    fn description(&self) -> String {
        self.label.clone()
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (Vec::new(), self.asset.iter().cloned().collect())
    }
}

/// Commits a validated working-copy mutation through the editor's global [`UndoStack`].
///
/// # Errors
/// Returns [`QueuePanelError`] if `after` fails [`RenderQueue::validate`].
pub fn commit_queue_edit(
    world: &mut World,
    after: RenderQueue,
    label: impl Into<String>,
    coalesce_key: Option<u64>,
) -> Result<(), QueuePanelError> {
    after
        .validate()
        .map_err(|e| QueuePanelError::new(e.code(), e.to_string()))?;
    let (before, path) = {
        let state = world.get_resource_or_insert_with(RenderQueueState::default);
        (state.queue.clone(), state.path.clone())
    };
    if before == after {
        return Ok(());
    }
    let document = path.clone().unwrap_or_else(|| "render_queue".to_string());
    let mut cmd = RenderQueueEdit {
        before,
        after,
        label: label.into(),
        document,
        asset: path,
        coalesce_key,
    };
    cmd.apply(world);
    let mut stack = world.remove_resource::<UndoStack>().unwrap_or_default();
    stack.push(Box::new(cmd));
    world.insert_resource(stack);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Document operations (Load, Save, Add, Remove, Move, Duplicate, Enable, Overrides)

fn project_root(world: &World) -> Result<PathBuf, QueuePanelError> {
    crate::mesh_source::project_root(world)
        .ok_or_else(|| QueuePanelError::new("render_queue_no_project", "open a project first"))
}

/// Loads a `.render_queue.ron` into the working copy without modifying disk until saved.
///
/// # Errors
/// Refuses missing project, bad path, unreadable file, or invalid `.render_queue.ron`.
pub fn load_queue(world: &mut World, path: &str) -> Result<Value, QueuePanelError> {
    let root = project_root(world)?;
    let trimmed = path.trim();
    if !trimmed.ends_with(RENDER_QUEUE_SUFFIX) {
        return Err(QueuePanelError::new(
            "render_queue_bad_path",
            format!("`{trimmed}` must be a project-relative path ending in {RENDER_QUEUE_SUFFIX}"),
        ));
    }
    let file = regia_core::project_path::resolve_read(&root, trimmed).map_err(|e| {
        QueuePanelError::new(
            "render_queue_bad_path",
            format!("{trimmed}: must be inside the project: {e}"),
        )
    })?;
    let text = std::fs::read_to_string(&file)
        .map_err(|e| QueuePanelError::new("render_queue_io", format!("cannot read {trimmed}: {e}")))?;
    let loaded = RenderQueue::from_ron(&text).map_err(|e| QueuePanelError::new(e.code(), e.to_string()))?;
    commit_queue_edit(world, loaded.clone(), "Load render queue", None)?;
    let mut state = world.get_resource_or_insert_with(RenderQueueState::default);
    state.path = Some(trimmed.to_string());
    state.path_input = trimmed.to_string();
    state.saved = Some(loaded);
    state.last_error = None;
    state.last_conflicts.clear();
    state.clamp_selection();
    Ok(state.state_json())
}

/// Saves the working copy atomically to `path` (or the currently loaded path).
///
/// # Errors
/// Refuses missing project, missing/invalid path, invalid queue, or write failure.
pub fn save_queue(world: &mut World, path: Option<&str>) -> Result<Value, QueuePanelError> {
    let root = project_root(world)?;
    let target = {
        let state = world.get_resource_or_insert_with(RenderQueueState::default);
        path.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| state.path.clone())
            .ok_or_else(|| {
                QueuePanelError::new(
                    "render_queue_bad_path",
                    "provide a project-relative path ending in .render_queue.ron",
                )
            })?
    };
    if !target.ends_with(RENDER_QUEUE_SUFFIX) {
        return Err(QueuePanelError::new(
            "render_queue_bad_path",
            format!("`{target}` must end in {RENDER_QUEUE_SUFFIX}"),
        ));
    }
    let file = regia_core::project_path::resolve_write(&root, &target).map_err(|e| {
        QueuePanelError::new(
            "path_outside_project",
            format!("{target}: must stay inside the project: {e}"),
        )
    })?;
    let queue = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .queue
        .clone();
    let text = queue
        .to_ron()
        .map_err(|e| QueuePanelError::new(e.code(), e.to_string()))?;
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| QueuePanelError::new("render_queue_io", format!("cannot create folder: {e}")))?;
    }
    crate::atomic_write::write_atomic(&file, text.as_bytes())
        .map_err(|e| QueuePanelError::new("render_queue_io", format!("cannot write {target}: {e}")))?;
    let mut state = world.get_resource_or_insert_with(RenderQueueState::default);
    state.path = Some(target.clone());
    state.path_input = target;
    state.saved = Some(queue);
    state.last_error = None;
    Ok(state.state_json())
}

/// Adds a sequence or `.render_job.ron` entry to the queue as one global undo step.
///
/// # Errors
/// Refuses invalid source path or queue entry cap overflow.
pub fn add_entry(world: &mut World, entry: RenderQueueEntry) -> Result<usize, QueuePanelError> {
    let mut next = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .queue
        .clone();
    if next.entries.len() >= MAX_QUEUE_ENTRIES {
        return Err(QueuePanelError::new(
            "render_queue_invalid",
            format!("queue is full (max {MAX_QUEUE_ENTRIES} entries)"),
        ));
    }
    let index = next.entries.len();
    next.entries.push(entry);
    commit_queue_edit(world, next, "Add render queue job", None)?;
    world
        .get_resource_or_insert_with(RenderQueueState::default)
        .selected = Some(index);
    Ok(index)
}

/// Removes entry `index` as one global undo step.
///
/// # Errors
/// Refuses an out-of-range index.
pub fn remove_entry(world: &mut World, index: usize) -> Result<(), QueuePanelError> {
    let mut next = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .queue
        .clone();
    if index >= next.entries.len() {
        return Err(QueuePanelError::new(
            "render_queue_bad_index",
            format!("entry index {index} out of range"),
        ));
    }
    next.entries.remove(index);
    commit_queue_edit(world, next, "Remove render queue job", None)
}

/// Moves entry `from` to `to` as one global undo step.
///
/// # Errors
/// Refuses out-of-range indices.
pub fn move_entry(world: &mut World, from: usize, to: usize) -> Result<(), QueuePanelError> {
    let mut next = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .queue
        .clone();
    if from >= next.entries.len() || to >= next.entries.len() {
        return Err(QueuePanelError::new(
            "render_queue_bad_index",
            format!("move indices {from} -> {to} out of range"),
        ));
    }
    if from == to {
        return Ok(());
    }
    let item = next.entries.remove(from);
    next.entries.insert(to, item);
    commit_queue_edit(world, next, "Reorder render queue job", None)?;
    world
        .get_resource_or_insert_with(RenderQueueState::default)
        .selected = Some(to);
    Ok(())
}

/// Duplicates entry `index` right after itself with a distinct output suffix, as one undo step.
///
/// # Errors
/// Refuses out-of-range index or queue cap overflow.
pub fn duplicate_entry(world: &mut World, index: usize) -> Result<usize, QueuePanelError> {
    let mut next = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .queue
        .clone();
    if index >= next.entries.len() {
        return Err(QueuePanelError::new(
            "render_queue_bad_index",
            format!("entry index {index} out of range"),
        ));
    }
    if next.entries.len() >= MAX_QUEUE_ENTRIES {
        return Err(QueuePanelError::new(
            "render_queue_invalid",
            format!("queue is full (max {MAX_QUEUE_ENTRIES} entries)"),
        ));
    }
    let mut copy = next.entries[index].clone();
    let base_name = copy.display_name();
    copy.name = format!("{base_name}_copy");
    if let Some(out) = &copy.overrides.out {
        copy.overrides.out = Some(format!("{}_copy", out.trim_end_matches('/')));
    } else {
        copy.overrides.out = Some(format!("renders/{}_copy", stem_name(copy.source.path())));
    }
    let inserted = index + 1;
    next.entries.insert(inserted, copy);
    commit_queue_edit(world, next, "Duplicate render queue job", None)?;
    world
        .get_resource_or_insert_with(RenderQueueState::default)
        .selected = Some(inserted);
    Ok(inserted)
}

/// Sets `enabled` on entry `index` as one global undo step.
///
/// # Errors
/// Refuses an out-of-range index.
pub fn set_entry_enabled(world: &mut World, index: usize, enabled: bool) -> Result<(), QueuePanelError> {
    let mut next = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .queue
        .clone();
    let Some(entry) = next.entries.get_mut(index) else {
        return Err(QueuePanelError::new(
            "render_queue_bad_index",
            format!("entry index {index} out of range"),
        ));
    };
    entry.enabled = enabled;
    commit_queue_edit(
        world,
        next,
        if enabled {
            "Enable render queue job"
        } else {
            "Disable render queue job"
        },
        None,
    )
}

/// Updates overrides (and optional name / level) on entry `index` as one global undo step.
///
/// # Errors
/// Refuses out-of-range index or invalid override fields.
pub fn set_entry_overrides(
    world: &mut World,
    index: usize,
    name: Option<String>,
    level: Option<Option<String>>,
    overrides: RenderQueueOverrides,
    coalesce_key: Option<u64>,
) -> Result<(), QueuePanelError> {
    let mut next = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .queue
        .clone();
    let Some(entry) = next.entries.get_mut(index) else {
        return Err(QueuePanelError::new(
            "render_queue_bad_index",
            format!("entry index {index} out of range"),
        ));
    };
    if let Some(n) = name {
        entry.name = n;
    }
    if let Some(lvl) = level {
        entry.level = lvl;
    }
    entry.overrides = overrides;
    commit_queue_edit(world, next, "Edit render queue job overrides", coalesce_key)
}

// ---------------------------------------------------------------------------------------------
// Execution (Start, Tick, Cancel, Unsaved checks)

/// Finds unsaved assets that block a separate-process queue run.
#[must_use]
pub fn unsaved_assets_for_separate_process(world: &World, state: &RenderQueueState) -> Vec<String> {
    let mut unsaved = Vec::new();
    if state.path.is_none() || state.is_dirty() {
        unsaved.push(
            state
                .path
                .clone()
                .unwrap_or_else(|| "<unsaved render queue>".to_string()),
        );
    }
    if world.get_resource::<UndoStack>().is_some_and(UndoStack::is_dirty)
        && let Some(open_level) = world.get_resource::<crate::level_io::OpenLevel>()
    {
        let label = open_level
            .path
            .as_ref()
            .map_or_else(|| "<unsaved level>".to_string(), |p| p.display().to_string());
        unsaved.push(label);
    }
    if let Some(root) = crate::mesh_source::project_root(world) {
        for entry in state.queue.entries.iter().filter(|e| e.enabled) {
            if let RenderQueueSource::Sequence(seq_path) = &entry.source
                && let Ok(file) = regia_core::project_path::resolve_read(&root, seq_path.trim())
                && let Ok(text) = std::fs::read_to_string(&file)
                && let Ok(saved) = Sequence::from_ron(&text)
                && crate::render_out_job::live_unsaved(world, seq_path.trim(), &saved).is_some()
                && !unsaved.iter().any(|u| u == seq_path.trim())
            {
                unsaved.push(seq_path.trim().to_string());
            }
        }
    }
    unsaved
}

/// Starts running all enabled jobs in list order (`Render all` / `editor.render_queue_start`).
///
/// # Errors
/// Refuses:
/// - `render_queue_no_project` when no project is open;
/// - `render_queue_busy` when a queue or single render-out is already running;
/// - `render_queue_empty` when the queue has no enabled entries;
/// - `render_queue_output_conflict` when two enabled entries write to the same output folder,
///   file pattern, and format (listing all conflicts before any rendering);
/// - `render_queue_unsaved_assets` in separate-process mode when any referenced asset has unsaved
///   editor changes (listing every unsaved asset).
pub fn start_queue(
    world: &mut World,
    separate_process: bool,
    dry_run: bool,
) -> Result<Value, QueuePanelError> {
    let root = project_root(world)?;
    let state = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .clone();
    if state.run.as_ref().is_some_and(RenderQueueRun::running) || render_out_host::job_running(world) {
        return Err(QueuePanelError::new(
            "render_queue_busy",
            "a render job or render queue is already running: cancel it or wait for it to finish",
        ));
    }
    if state.queue.enabled_count() == 0 {
        return Err(QueuePanelError::new(
            "render_queue_empty",
            "the render queue has no enabled jobs to render",
        ));
    }
    let conflicts = state.queue.detect_output_conflicts(Some(&root));
    if !conflicts.is_empty() {
        let list: Vec<Value> = conflicts
            .iter()
            .map(|c| {
                json!({
                    "first_index": c.first_index,
                    "first_name": c.first_name,
                    "second_index": c.second_index,
                    "second_name": c.second_name,
                    "out": c.out,
                    "path": c.path,
                    "format": c.format,
                    "message": c.to_string(),
                })
            })
            .collect();
        let summary = conflicts
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("; ");
        if let Some(mut st) = world.get_resource_mut::<RenderQueueState>() {
            st.last_conflicts = conflicts;
            st.last_error = Some(format!("output conflict: {summary}"));
        }
        return Err(QueuePanelError::with_extra(
            "render_queue_output_conflict",
            format!("refused before rendering due to output conflicts: {summary}"),
            json!({ "conflicts": list }),
        ));
    }
    if let Some(mut st) = world.get_resource_mut::<RenderQueueState>() {
        st.last_conflicts.clear();
        st.last_error = None;
    }

    if separate_process {
        let unsaved = unsaved_assets_for_separate_process(world, &state);
        if !unsaved.is_empty() {
            let msg = format!(
                "separate-process render requires saved assets; unsaved: {}",
                unsaved.join(", ")
            );
            if let Some(mut st) = world.get_resource_mut::<RenderQueueState>() {
                st.last_error = Some(msg.clone());
            }
            return Err(QueuePanelError::with_extra(
                "render_queue_unsaved_assets",
                msg,
                json!({ "unsaved": unsaved }),
            ));
        }
        let queue_path = state
            .path
            .clone()
            .ok_or_else(|| QueuePanelError::new("render_queue_unsaved_assets", "save the queue first"))?;
        let args = vec![
            "render".to_string(),
            "--project".to_string(),
            root.display().to_string(),
            "--queue".to_string(),
            queue_path.clone(),
        ];
        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "separate_process": true,
                "command": args,
                "enabled_jobs": state.queue.enabled_count(),
            }));
        }
        let jobs = initial_job_records(&state.queue);
        let run = RenderQueueRun {
            state: QueueRunState::Running,
            entries: state.queue.entries.clone(),
            jobs,
            active_slot: None,
            resume_shots: false,
            cancel: CancelToken::new(),
            cancel_sent: false,
            separate_process: true,
            process_command: Some(args.clone()),
            reported: None,
        };
        let mut st = world.get_resource_or_insert_with(RenderQueueState::default);
        st.run = Some(run);
        return Ok(json!({
            "task": RENDER_QUEUE_TASK,
            "separate_process": true,
            "command": args,
            "run_state": "running",
        }));
    }

    if dry_run {
        return Ok(json!({
            "dry_run": true,
            "separate_process": false,
            "enabled_jobs": state.queue.enabled_count(),
            "conflicts": [],
        }));
    }

    crate::seq_tracks::stop_preview(world);
    let resume_shots = if let Some(mut shots) = world.get_resource_mut::<regia_framework::shots::ShotPlayer>()
    {
        let playing = shots.is_playing();
        shots.pause();
        playing
    } else {
        false
    };

    let jobs = initial_job_records(&state.queue);
    let mut run = RenderQueueRun {
        state: QueueRunState::Running,
        entries: state.queue.entries.clone(),
        jobs,
        active_slot: None,
        resume_shots,
        cancel: CancelToken::new(),
        cancel_sent: false,
        separate_process: false,
        process_command: None,
        reported: None,
    };

    advance_to_next_job(world, &mut run);
    publish_task_row(world, &run);
    record_event(world, &run);
    let answer = json!({
        "task": RENDER_QUEUE_TASK,
        "run_state": run.state.name(),
        "jobs": run.jobs.iter().map(QueueJobRecord::to_json).collect::<Vec<_>>(),
        "summary": run.summary_json(),
    });
    if run.state != QueueRunState::Running {
        finish_run(world, &mut run);
    }
    world.get_resource_or_insert_with(RenderQueueState::default).run = Some(run);
    Ok(answer)
}

fn initial_job_records(queue: &RenderQueue) -> Vec<QueueJobRecord> {
    queue
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let out = entry
                .overrides
                .out
                .clone()
                .unwrap_or_else(|| format!("renders/{}", stem_name(entry.source.path())));
            QueueJobRecord {
                index,
                name: entry.display_name(),
                source: entry.source.path().to_string(),
                out,
                status: if entry.enabled {
                    QueueJobStatus::Queued
                } else {
                    QueueJobStatus::Disabled
                },
                frame: 0,
                frames: 0,
                elapsed_s: 0.0,
                eta_s: None,
                manifest: None,
                first_hash: None,
                error_code: None,
                error: None,
                render_job_id: None,
                snapshot: None,
                started_at: None,
            }
        })
        .collect()
}

/// Cancels the active queue run: stops the active render-out at the next frame boundary and marks
/// all remaining queued jobs as cancelled. Returns whether a run was active.
pub fn cancel_queue(world: &mut World) -> bool {
    let running = world
        .get_resource::<RenderQueueState>()
        .and_then(|s| s.run.as_ref())
        .is_some_and(RenderQueueRun::running);
    if !running {
        return false;
    }
    if let Some(state) = world.get_resource::<RenderQueueState>()
        && let Some(run) = &state.run
    {
        run.cancel.cancel();
    }
    tick(world);
    true
}

/// Advances the active Render Queue run by one editor frame (`crate::editor_jobs::tick`).
pub fn tick(world: &mut World) {
    let Some(mut run) = world
        .get_resource::<RenderQueueState>()
        .and_then(|s| s.run.clone())
    else {
        return;
    };
    if !run.running() || run.separate_process {
        return;
    }
    let _span = tracing::info_span!(
        "editor_render_queue_tick",
        active_slot = ?run.active_slot
    )
    .entered();

    if run.cancel.is_cancelled() {
        for job in &mut run.jobs {
            if job.status == QueueJobStatus::Queued {
                job.status = QueueJobStatus::Cancelled;
            }
        }
        if let Some(slot) = run.active_slot
            && !run.cancel_sent
            && let Some(job_id) = run.jobs[slot].render_job_id
        {
            run.cancel_sent = true;
            if let Err(e) = render_out_host::cancel(world, &json!({ "job": job_id })) {
                tracing::warn!(target: "regia_editor", "render queue cancel: {}", e.message);
            }
        }
    }

    if let Some(slot) = run.active_slot {
        let Some(job_id) = run.jobs[slot].render_job_id else {
            run.active_slot = None;
            advance_to_next_job(world, &mut run);
            finalize_or_store(world, run);
            return;
        };
        let params = json!({
            "job": job_id,
            "hashes": run.jobs[slot].first_hash.is_none(),
        });
        match render_out_host::progress(world, &params) {
            Ok(progress) => {
                let job = &mut run.jobs[slot];
                job.frame = progress.get("frame").and_then(Value::as_u64).unwrap_or(job.frame);
                job.frames = progress
                    .get("frames")
                    .and_then(Value::as_u64)
                    .unwrap_or(job.frames);
                if let Some(started) = job.started_at {
                    let elapsed = started.elapsed().as_secs_f64();
                    job.elapsed_s = elapsed;
                    job.eta_s = if job.frame > 0 && job.frames > job.frame {
                        Some(elapsed * (job.frames - job.frame) as f64 / job.frame as f64)
                    } else {
                        None
                    };
                }
                if job.first_hash.is_none() {
                    job.first_hash = progress
                        .pointer("/hashes/hashes/0")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
                match progress.get("status").and_then(Value::as_str) {
                    Some("done") => {
                        job.status = QueueJobStatus::Done;
                        job.eta_s = Some(0.0);
                        job.manifest = progress
                            .get("manifest")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let snap = job.snapshot.take();
                        remove_snapshot(world, snap.as_deref());
                        run.active_slot = None;
                        run.cancel_sent = false;
                        if run.cancel.is_cancelled() {
                            mark_remaining_cancelled(&mut run);
                            run.state = QueueRunState::Cancelled;
                        } else {
                            advance_to_next_job(world, &mut run);
                        }
                    }
                    Some("cancelled") => {
                        job.status = QueueJobStatus::Cancelled;
                        job.eta_s = None;
                        let snap = job.snapshot.take();
                        remove_snapshot(world, snap.as_deref());
                        run.active_slot = None;
                        run.cancel_sent = false;
                        mark_remaining_cancelled(&mut run);
                        run.state = QueueRunState::Cancelled;
                    }
                    Some("failed") => {
                        job.status = QueueJobStatus::Failed;
                        job.eta_s = None;
                        job.error_code = Some("render_out_failed".to_string());
                        job.error = progress.get("error").and_then(Value::as_str).map(str::to_string);
                        let snap = job.snapshot.take();
                        remove_snapshot(world, snap.as_deref());
                        run.active_slot = None;
                        run.cancel_sent = false;
                        if run.cancel.is_cancelled() {
                            mark_remaining_cancelled(&mut run);
                            run.state = QueueRunState::Cancelled;
                        } else {
                            advance_to_next_job(world, &mut run);
                        }
                    }
                    _ => {}
                }
            }
            Err(e) => {
                let job = &mut run.jobs[slot];
                job.status = QueueJobStatus::Failed;
                job.error_code = Some("render_out_progress_error".to_string());
                job.error = Some(e.message);
                let snap = job.snapshot.take();
                remove_snapshot(world, snap.as_deref());
                run.active_slot = None;
                run.cancel_sent = false;
                if run.cancel.is_cancelled() {
                    mark_remaining_cancelled(&mut run);
                    run.state = QueueRunState::Cancelled;
                } else {
                    advance_to_next_job(world, &mut run);
                }
            }
        }
    } else if run.cancel.is_cancelled() {
        mark_remaining_cancelled(&mut run);
        run.state = QueueRunState::Cancelled;
    } else {
        advance_to_next_job(world, &mut run);
    }

    finalize_or_store(world, run);
}

fn mark_remaining_cancelled(run: &mut RenderQueueRun) {
    for job in &mut run.jobs {
        if matches!(job.status, QueueJobStatus::Queued | QueueJobStatus::Running) {
            job.status = QueueJobStatus::Cancelled;
        }
    }
}

fn finalize_or_store(world: &mut World, mut run: RenderQueueRun) {
    if run.running() {
        publish_task_row(world, &run);
        let cur_frame = run.active_slot.map_or(0, |s| run.jobs[s].frame);
        let key = (run.active_slot, cur_frame);
        if run.reported != Some(key) {
            record_event(world, &run);
            run.reported = Some(key);
        }
    } else {
        finish_run(world, &mut run);
    }
    if let Some(mut st) = world.get_resource_mut::<RenderQueueState>() {
        st.run = Some(run);
    }
}

fn finish_run(world: &mut World, run: &mut RenderQueueRun) {
    if std::mem::take(&mut run.resume_shots)
        && let Some(mut shots) = world.get_resource_mut::<regia_framework::shots::ShotPlayer>()
    {
        shots.set_playing(true);
    }
    for job in &mut run.jobs {
        let snap = job.snapshot.take();
        remove_snapshot(world, snap.as_deref());
    }
    if let Some(mut tasks) = world.get_resource_mut::<BackgroundTasks>() {
        tasks.finish(RENDER_QUEUE_TASK);
    }
    record_event(world, run);
}

/// Starts the next `Queued` job in order, marking synchronous failures and continuing until either
/// a job begins rendering or no queued jobs remain.
fn advance_to_next_job(world: &mut World, run: &mut RenderQueueRun) {
    let Some(root) = crate::mesh_source::project_root(world) else {
        for job in &mut run.jobs {
            if job.status == QueueJobStatus::Queued {
                job.status = QueueJobStatus::Failed;
                job.error_code = Some("render_queue_no_project".to_string());
                job.error = Some("project closed during queue run".to_string());
            }
        }
        run.state = QueueRunState::Finished;
        return;
    };

    loop {
        let Some(slot) = run.jobs.iter().position(|j| j.status == QueueJobStatus::Queued) else {
            run.active_slot = None;
            if run.state == QueueRunState::Running {
                run.state = if run.cancel.is_cancelled() {
                    QueueRunState::Cancelled
                } else {
                    QueueRunState::Finished
                };
            }
            return;
        };

        if run.cancel.is_cancelled() {
            mark_remaining_cancelled(run);
            run.state = QueueRunState::Cancelled;
            return;
        }

        let entry = run.entries[slot].clone();
        match start_single_entry(world, &root, slot, &entry) {
            Ok(started) => {
                let rec = &mut run.jobs[slot];
                rec.status = QueueJobStatus::Running;
                rec.render_job_id = Some(started.job_id);
                rec.frames = started.frames;
                rec.out = started.out;
                rec.snapshot = started.snapshot;
                rec.started_at = Some(Instant::now());
                run.active_slot = Some(slot);
                run.cancel_sent = false;
                return;
            }
            Err((code, message)) => {
                let rec = &mut run.jobs[slot];
                rec.status = QueueJobStatus::Failed;
                rec.error_code = Some(code);
                rec.error = Some(message);
                // Failure does not stop the queue: loop to the next queued entry.
            }
        }
    }
}

/// Job id, planned frame count, output path, and optional unsaved-sequence snapshot.
struct StartedEntry {
    job_id: u64,
    frames: u64,
    out: String,
    snapshot: Option<String>,
}

/// Agent error code and message when one queue entry does not start.
type EntryStartError = (String, String);

fn start_single_entry(
    world: &mut World,
    root: &std::path::Path,
    slot: usize,
    entry: &RenderQueueEntry,
) -> Result<StartedEntry, EntryStartError> {
    let mut resolve_ctx = EntryResolveContext::default();
    let mut snapshot_path: Option<String> = None;

    if let RenderQueueSource::Sequence(seq_path) = &entry.source {
        let trimmed = seq_path.trim();
        if let Ok(file) = regia_core::project_path::resolve_read(root, trimmed)
            && let Ok(text) = std::fs::read_to_string(&file)
            && let Ok(saved) = Sequence::from_ron(&text)
        {
            if let Some(live) = crate::render_out_job::live_unsaved(world, trimmed, &saved) {
                let snap = format!("{SNAPSHOT_DIR}/{slot}_{}.seq.ron", stem_name(trimmed));
                write_sequence_snapshot(root, &snap, &live)?;
                resolve_ctx.host_bindings = crate::render_out_job::bindings_for(world, trimmed, &live);
                resolve_ctx.sequence_override = Some(snap.clone());
                resolve_ctx.live_sequence = Some(live);
                snapshot_path = Some(snap);
            } else {
                resolve_ctx.host_bindings = crate::render_out_job::bindings_for(world, trimmed, &saved);
            }
        }
    }

    let job: RenderJob = match resolve_entry_job(entry, root, &resolve_ctx) {
        Ok(job) => job,
        Err(err) => {
            remove_snapshot(world, snapshot_path.as_deref());
            return Err((err.code.to_string(), err.message));
        }
    };
    let out = job.out.clone();
    let text = match job.to_ron() {
        Ok(text) => text,
        Err(err) => {
            remove_snapshot(world, snapshot_path.as_deref());
            return Err((err.code().to_string(), err.to_string()));
        }
    };
    let started = match render_out_host::out_job(world, &json!({ "job": text })) {
        Ok(started) => started,
        Err(err) => {
            remove_snapshot(world, snapshot_path.as_deref());
            let code = err
                .data
                .as_ref()
                .and_then(|d| d.get("code").or_else(|| d.get("reason")))
                .and_then(Value::as_str)
                .unwrap_or("render_out_refused")
                .to_string();
            return Err((code, err.message));
        }
    };
    let id = started.get("job").and_then(Value::as_u64).ok_or_else(|| {
        remove_snapshot(world, snapshot_path.as_deref());
        (
            "render_out_no_id".to_string(),
            "render.out_job returned no job id".to_string(),
        )
    })?;
    let frames = started
        .get("plan")
        .and_then(|p| p.get("frames"))
        .and_then(Value::as_u64)
        .or_else(|| started.pointer("/request/frames").and_then(Value::as_u64))
        .unwrap_or(0);
    Ok(StartedEntry {
        job_id: id,
        frames,
        out,
        snapshot: snapshot_path,
    })
}

fn write_sequence_snapshot(
    root: &std::path::Path,
    rel: &str,
    sequence: &Sequence,
) -> Result<(), (String, String)> {
    let file = regia_core::project_path::resolve_write(root, rel)
        .map_err(|e| ("render_queue_io".to_string(), format!("{rel}: {e}")))?;
    let text = sequence
        .to_ron()
        .map_err(|e| ("render_queue_bad_sequence".to_string(), e.to_string()))?;
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| {
            (
                "render_queue_io".to_string(),
                format!("cannot create snapshot dir: {e}"),
            )
        })?;
    }
    crate::atomic_write::write_atomic(&file, text.as_bytes())
        .map_err(|e| ("render_queue_io".to_string(), format!("cannot write {rel}: {e}")))
}

fn remove_snapshot(world: &World, snapshot: Option<&str>) {
    if let (Some(rel), Some(root)) = (snapshot, crate::mesh_source::project_root(world))
        && let Ok(file) = regia_core::project_path::resolve_write(&root, rel)
    {
        let _ = std::fs::remove_file(file);
    }
}

fn publish_task_row(world: &mut World, run: &RenderQueueRun) {
    let total_enabled = run
        .jobs
        .iter()
        .filter(|j| j.status != QueueJobStatus::Disabled)
        .count()
        .max(1);
    let completed = run
        .jobs
        .iter()
        .filter(|j| {
            matches!(
                j.status,
                QueueJobStatus::Done | QueueJobStatus::Failed | QueueJobStatus::Cancelled
            )
        })
        .count();
    let active_frac = run.active_slot.map_or(0.0, |s| {
        let j = &run.jobs[s];
        if j.frames == 0 {
            0.0
        } else {
            j.frame as f32 / j.frames as f32
        }
    });
    let progress = ((completed as f32 + active_frac) / total_enabled as f32).clamp(0.0, 1.0);
    let label = match run.active_slot {
        Some(s) => {
            let j = &run.jobs[s];
            format!(
                "render queue: {} ({}/{} frames, job {}/{})",
                j.name,
                j.frame,
                j.frames,
                completed + 1,
                total_enabled
            )
        }
        None => format!("render queue ({completed}/{total_enabled})"),
    };
    world
        .get_resource_or_insert_with(BackgroundTasks::default)
        .publish(TaskRow {
            id: RENDER_QUEUE_TASK.to_string(),
            label,
            progress: Some(progress),
            cancel: run.cancel.clone(),
        });
}

fn record_event(world: &mut World, run: &RenderQueueRun) {
    let frame = world
        .get_resource::<regia_app::prelude::Time>()
        .map_or(0, regia_app::prelude::Time::frame_count);
    if let Some(mut log) = world.get_resource_mut::<regia_agent::AgentEventLog>() {
        log.push_host(
            frame,
            RENDER_QUEUE_EVENT,
            json!({
                "task": RENDER_QUEUE_TASK,
                "run_state": run.state.name(),
                "jobs": run.jobs.iter().map(QueueJobRecord::to_json).collect::<Vec<_>>(),
                "summary": run.summary_json(),
            }),
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Menu & UI Panel

/// Sequence ▸ Render Queue: opens the dockable Render Queue panel.
pub fn menu_item(ui: &mut egui::Ui, world: &mut World) -> Option<String> {
    if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::SEQUENCE_RENDER_QUEUE)
        .on_hover_text(crate::tr!(
            "ed-render-queue-panel-open-tip",
            "Open the Render Queue panel to queue and batch-render multiple sequences"
        ))
        .clicked()
    {
        ui.close();
        crate::editor_layout::LayoutRequests::push(
            world,
            crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::RenderQueue),
        );
    }
    None
}

enum PanelAction {
    Load(String),
    Save(Option<String>),
    AddSequence(String),
    AddJobFile(String),
    Remove(usize),
    Move(usize, usize),
    Duplicate(usize),
    SetEnabled(usize, bool),
    SetOverrides {
        index: usize,
        name: Option<String>,
        level: Option<Option<String>>,
        overrides: RenderQueueOverrides,
    },
    Start {
        separate_process: bool,
    },
    Cancel,
}

/// Draws the dockable Render Queue panel (`Panel::RenderQueue`).
pub fn render_queue_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!("editor_render_queue_panel_ui").entered();
    let has_project = crate::mesh_source::project_root(world).is_some();
    let open_sequence = world
        .get_resource::<crate::seq_curve_panel::SeqCurvePanel>()
        .and_then(|p| p.paths.values().next().cloned());

    let mut state = world.remove_resource::<RenderQueueState>().unwrap_or_default();
    let busy = state.run.as_ref().is_some_and(RenderQueueRun::running);
    let mut actions: Vec<PanelAction> = Vec::new();

    // Header / toolbar.
    ui.horizontal_wrapped(|ui| {
        ui.heading(crate::tr!("ed-render-queue-panel-title", "Render Queue"));
        if state.is_dirty() {
            ui.colored_label(
                crate::theme::tone(ui.ctx(), crate::theme::Tone::Warn, egui::Color32::YELLOW),
                crate::tr!("ed-render-queue-panel-unsaved-badge", "(unsaved)"),
            );
        }
        ui.separator();
        let path_edit = ui.add_enabled(
            !busy,
            egui::TextEdit::singleline(&mut state.path_input)
                .desired_width(180.0)
                .hint_text(crate::tr!(
                    "ed-render-queue-panel-file-hint",
                    "assets/cine/batch.render_queue.ron"
                )),
        );
        crate::a11y_audit::name(
            path_edit,
            egui::WidgetType::TextEdit,
            &crate::tr!("ed-render-queue-panel-file-path", "Render queue file path"),
        );
        if crate::agent_parity::action_enabled(
            ui,
            has_project && !busy,
            &crate::agent_parity::RENDER_QUEUE_LOAD,
            None,
        )
        .clicked()
        {
            actions.push(PanelAction::Load(state.path_input.clone()));
        }
        if crate::agent_parity::action_enabled(
            ui,
            has_project && !busy,
            &crate::agent_parity::RENDER_QUEUE_SAVE,
            None,
        )
        .clicked()
        {
            let target = (!state.path_input.trim().is_empty()).then(|| state.path_input.clone());
            actions.push(PanelAction::Save(target));
        }
        ui.separator();
        if busy {
            if crate::agent_parity::action_button(ui, &crate::agent_parity::RENDER_QUEUE_CANCEL).clicked() {
                actions.push(PanelAction::Cancel);
            }
        } else if crate::agent_parity::action_enabled(
            ui,
            has_project && state.queue.enabled_count() > 0,
            &crate::agent_parity::RENDER_QUEUE_START,
            None,
        )
        .clicked()
        {
            actions.push(PanelAction::Start {
                separate_process: state.separate_process,
            });
        }
        let sep = ui.add_enabled(
            !busy,
            egui::Checkbox::new(
                &mut state.separate_process,
                crate::tr!("ed-render-queue-panel-separate-process", "Separate process"),
            ),
        );
        crate::a11y_audit::name(
            sep,
            egui::WidgetType::Checkbox,
            &crate::tr!(
                "ed-render-queue-panel-separate-process-a11y",
                "Run render queue in separate process"
            ),
        );
    });

    // Add job bar + drag-and-drop hint.
    ui.horizontal_wrapped(|ui| {
        let add_edit = ui.add_enabled(
            !busy,
            egui::TextEdit::singleline(&mut state.add_path_input)
                .desired_width(220.0)
                .hint_text(crate::tr!(
                    "ed-render-queue-panel-add-hint",
                    "assets/cine/intro.seq.ron or .render_job.ron"
                )),
        );
        crate::a11y_audit::name(
            add_edit,
            egui::WidgetType::TextEdit,
            &crate::tr!("ed-render-queue-panel-add-path", "Sequence or render job path"),
        );
        if crate::agent_parity::action_enabled(
            ui,
            !busy,
            &crate::agent_parity::RENDER_QUEUE_ADD_SEQUENCE,
            None,
        )
        .clicked()
        {
            let candidate = if state.add_path_input.trim().is_empty() {
                open_sequence.clone().unwrap_or_default()
            } else {
                state.add_path_input.trim().to_string()
            };
            actions.push(PanelAction::AddSequence(candidate));
        }
        if crate::agent_parity::action_enabled(ui, !busy, &crate::agent_parity::RENDER_QUEUE_ADD_JOB, None)
            .clicked()
        {
            actions.push(PanelAction::AddJobFile(state.add_path_input.trim().to_string()));
        }
    });

    // Drag-and-drop drop zone for Content Browser `.seq.ron` and `.render_job.ron` assets.
    let drop_frame = egui::Frame::group(ui.style());
    let drop_resp = drop_frame
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if state.queue.entries.is_empty() {
                ui.label(crate::tr!(
                    "ed-render-queue-panel-empty-hint",
                    "Queue is empty. Add a .seq.ron or .render_job.ron above, or drag sequence assets here."
                ));
            } else {
                draw_entry_list(ui, &mut state, busy, &mut actions);
            }
        })
        .response;
    if !busy
        && let Some(drag) = egui::DragAndDrop::payload::<crate::dnd::ContentDrag>(ui.ctx())
        && (drag.path.ends_with(".seq.ron") || drag.path.ends_with(".render_job.ron"))
    {
        if drop_resp.hovered() {
            ui.painter().rect_stroke(
                drop_resp.rect,
                4.0,
                egui::Stroke::new(2.0, ui.visuals().selection.stroke.color),
                egui::StrokeKind::Inside,
            );
        }
        if let Some(released) = drop_resp.dnd_release_payload::<crate::dnd::ContentDrag>() {
            if released.path.ends_with(".seq.ron") {
                actions.push(PanelAction::AddSequence(released.path.clone()));
            } else if released.path.ends_with(".render_job.ron") {
                actions.push(PanelAction::AddJobFile(released.path.clone()));
            }
        }
    }

    // Selected job override inspector.
    if let Some(sel) = state.selected
        && sel < state.queue.entries.len()
    {
        ui.separator();
        draw_override_editor(ui, &state.queue.entries[sel], sel, busy, &mut actions);
    }

    // Run summary and error banners.
    if let Some(run) = &state.run {
        ui.separator();
        draw_run_summary(ui, run);
    }
    if let Some(error) = &state.last_error {
        ui.colored_label(
            crate::theme::tone(ui.ctx(), crate::theme::Tone::Error, egui::Color32::LIGHT_RED),
            error,
        );
    }

    world.insert_resource(state);

    for action in actions {
        let result: Result<(), String> = match action {
            PanelAction::Load(path) => load_queue(world, &path).map(|_| ()).map_err(|e| e.message),
            PanelAction::Save(path) => save_queue(world, path.as_deref())
                .map(|_| ())
                .map_err(|e| e.message),
            PanelAction::AddSequence(path) => add_entry(world, RenderQueueEntry::from_sequence(path))
                .map(|_| ())
                .map_err(|e| e.message),
            PanelAction::AddJobFile(path) => add_entry(world, RenderQueueEntry::from_job_file(path))
                .map(|_| ())
                .map_err(|e| e.message),
            PanelAction::Remove(idx) => remove_entry(world, idx).map_err(|e| e.message),
            PanelAction::Move(from, to) => move_entry(world, from, to).map_err(|e| e.message),
            PanelAction::Duplicate(idx) => duplicate_entry(world, idx).map(|_| ()).map_err(|e| e.message),
            PanelAction::SetEnabled(idx, enabled) => {
                set_entry_enabled(world, idx, enabled).map_err(|e| e.message)
            }
            PanelAction::SetOverrides {
                index,
                name,
                level,
                overrides,
            } => set_entry_overrides(world, index, name, level, overrides, Some(index as u64 + 1))
                .map_err(|e| e.message),
            PanelAction::Start { separate_process } => start_queue(world, separate_process, false)
                .map(|_| ())
                .map_err(|e| e.message),
            PanelAction::Cancel => {
                cancel_queue(world);
                Ok(())
            }
        };
        if let Err(msg) = result
            && let Some(mut st) = world.get_resource_mut::<RenderQueueState>()
        {
            st.last_error = Some(msg);
        }
    }
}

fn draw_entry_list(
    ui: &mut egui::Ui,
    state: &mut RenderQueueState,
    busy: bool,
    actions: &mut Vec<PanelAction>,
) {
    let count = state.queue.entries.len();
    egui::ScrollArea::vertical()
        .id_salt("render_queue_rows")
        .max_height(200.0)
        .show_rows(ui, ROW_HEIGHT, count, |ui, range| {
            for idx in range {
                let entry = &state.queue.entries[idx];
                let selected = state.selected == Some(idx);
                let job_rec = state
                    .run
                    .as_ref()
                    .and_then(|r| r.jobs.get(idx))
                    .filter(|j| j.index == idx);
                ui.push_id(idx, |ui| {
                    ui.horizontal(|ui| {
                        let mut enabled = entry.enabled;
                        let chk = ui.add_enabled(!busy, egui::Checkbox::without_text(&mut enabled));
                        crate::a11y_audit::name(
                            chk.clone(),
                            egui::WidgetType::Checkbox,
                            &crate::tr!(
                                "ed-render-queue-panel-enable-job",
                                "Enable job { $name }",
                                name = entry.display_name()
                            ),
                        );
                        if chk.changed() {
                            actions.push(PanelAction::SetEnabled(idx, enabled));
                        }
                        let row_label =
                            format!("#{} {} ({})", idx + 1, entry.display_name(), entry.source.path());
                        if ui.selectable_label(selected, row_label).clicked() {
                            state.selected = Some(idx);
                        }
                        if let Some(rec) = job_rec {
                            let (text, color) = format_job_badge(ui, rec);
                            ui.colored_label(color, text);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if crate::agent_parity::action_enabled(
                                ui,
                                !busy,
                                &crate::agent_parity::RENDER_QUEUE_REMOVE,
                                None,
                            )
                            .clicked()
                            {
                                actions.push(PanelAction::Remove(idx));
                            }
                            if crate::agent_parity::action_enabled(
                                ui,
                                !busy,
                                &crate::agent_parity::RENDER_QUEUE_DUPLICATE,
                                None,
                            )
                            .clicked()
                            {
                                actions.push(PanelAction::Duplicate(idx));
                            }
                            if crate::agent_parity::action_enabled(
                                ui,
                                !busy && idx + 1 < count,
                                &crate::agent_parity::RENDER_QUEUE_MOVE_DOWN,
                                None,
                            )
                            .clicked()
                            {
                                actions.push(PanelAction::Move(idx, idx + 1));
                            }
                            if crate::agent_parity::action_enabled(
                                ui,
                                !busy && idx > 0,
                                &crate::agent_parity::RENDER_QUEUE_MOVE_UP,
                                None,
                            )
                            .clicked()
                            {
                                actions.push(PanelAction::Move(idx, idx - 1));
                            }
                        });
                    });
                });
            }
        });
}

fn format_job_badge(ui: &egui::Ui, rec: &QueueJobRecord) -> (String, egui::Color32) {
    match rec.status {
        QueueJobStatus::Disabled => ("disabled".to_string(), ui.visuals().weak_text_color()),
        QueueJobStatus::Queued => ("queued".to_string(), ui.visuals().weak_text_color()),
        QueueJobStatus::Running => {
            let eta = rec.eta_s.map_or_else(|| "?".to_string(), |s| format!("{s:.1}s"));
            (
                format!(
                    "running {}/{} ({:.1}s elapsed, ~{} left)",
                    rec.frame, rec.frames, rec.elapsed_s, eta
                ),
                ui.visuals().selection.stroke.color,
            )
        }
        QueueJobStatus::Done => (
            format!("done -> {}", rec.out),
            crate::theme::tone(ui.ctx(), crate::theme::Tone::Ok, egui::Color32::LIGHT_GREEN),
        ),
        QueueJobStatus::Failed => (
            format!("failed ({})", rec.error.as_deref().unwrap_or("error")),
            crate::theme::tone(ui.ctx(), crate::theme::Tone::Error, egui::Color32::LIGHT_RED),
        ),
        QueueJobStatus::Cancelled => (
            "cancelled".to_string(),
            crate::theme::tone(ui.ctx(), crate::theme::Tone::Warn, egui::Color32::YELLOW),
        ),
    }
}

fn draw_override_editor(
    ui: &mut egui::Ui,
    entry: &RenderQueueEntry,
    index: usize,
    busy: bool,
    actions: &mut Vec<PanelAction>,
) {
    let mut name = entry.name.clone();
    let mut level = entry.level.clone().unwrap_or_default();
    let mut ov = entry.overrides.clone();
    let mut out = ov.out.clone().unwrap_or_default();
    let mut pattern = ov.path.clone().unwrap_or_default();
    let mut format = ov.format.clone().unwrap_or_else(|| "png".to_string());
    let mut start = ov.start.unwrap_or(0);
    let mut whole = ov.end.is_none();
    let mut end = ov.end.unwrap_or(start + 1);
    let mut width = ov.width.unwrap_or(1920);
    let mut height = ov.height.unwrap_or(1080);
    let mut fps = ov.fps.unwrap_or(30);
    let mut changed = false;

    ui.label(crate::tr!(
        "ed-render-queue-panel-overrides-heading",
        "Job #{ $num } overrides",
        num = index + 1
    ));
    ui.add_enabled_ui(!busy, |ui| {
        egui::Grid::new("render_queue_override_grid")
            .num_columns(2)
            .show(ui, |ui| {
                ui.label(crate::tr!("ed-render-queue-panel-job-name", "Name"));
                let r = ui.text_edit_singleline(&mut name);
                crate::a11y_audit::name(
                    r.clone(),
                    egui::WidgetType::TextEdit,
                    &crate::tr!("ed-render-queue-panel-job-name-a11y", "Job name"),
                );
                changed |= r.changed();
                ui.end_row();

                ui.label(crate::tr!("ed-render-queue-panel-out-folder", "Output folder"));
                let r = ui.text_edit_singleline(&mut out);
                crate::a11y_audit::name(
                    r.clone(),
                    egui::WidgetType::TextEdit,
                    &crate::tr!("ed-render-queue-panel-out-folder-a11y", "Job output folder"),
                );
                changed |= r.changed();
                ui.end_row();

                ui.label(crate::tr!("ed-render-queue-panel-pattern", "File pattern"));
                let r = ui.add(egui::TextEdit::singleline(&mut pattern).hint_text("{take}/{take}"));
                crate::a11y_audit::name(
                    r.clone(),
                    egui::WidgetType::TextEdit,
                    &crate::tr!("ed-render-queue-panel-pattern-a11y", "Output file name pattern"),
                );
                changed |= r.changed();
                ui.end_row();

                ui.label(crate::tr!("ed-render-queue-panel-format", "Format"));
                egui::ComboBox::from_id_salt("render_queue_format_combo")
                    .selected_text(format.clone())
                    .show_ui(ui, |ui| {
                        for fmt in QUEUE_FORMATS {
                            if ui
                                .selectable_value(&mut format, (*fmt).to_string(), *fmt)
                                .changed()
                            {
                                changed = true;
                            }
                        }
                    });
                ui.end_row();

                ui.label(crate::tr!("ed-render-queue-panel-frames", "Frames"));
                ui.horizontal(|ui| {
                    changed |= ui.add(egui::DragValue::new(&mut start).prefix("from ")).changed();
                    ui.add_enabled_ui(!whole, |ui| {
                        changed |= ui.add(egui::DragValue::new(&mut end).prefix("to ")).changed();
                    });
                    changed |= ui
                        .checkbox(
                            &mut whole,
                            crate::tr!("ed-render-queue-panel-whole", "to the end"),
                        )
                        .changed();
                });
                ui.end_row();

                ui.label(crate::tr!("ed-render-queue-panel-size", "Size"));
                ui.horizontal(|ui| {
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut width)
                                .range(1..=MAX_QUEUE_SIZE)
                                .suffix(" px"),
                        )
                        .changed();
                    ui.label("×");
                    changed |= ui
                        .add(
                            egui::DragValue::new(&mut height)
                                .range(1..=MAX_QUEUE_SIZE)
                                .suffix(" px"),
                        )
                        .changed();
                    changed |= ui
                        .add(egui::DragValue::new(&mut fps).range(1..=1000).suffix(" fps"))
                        .changed();
                });
                ui.end_row();

                ui.label(crate::tr!("ed-render-queue-panel-level", "Level (optional)"));
                let r = ui.add(egui::TextEdit::singleline(&mut level).hint_text(crate::tr!(
                    "ed-render-queue-panel-level-hint",
                    "assets/levels/main.level.ron"
                )));
                crate::a11y_audit::name(
                    r.clone(),
                    egui::WidgetType::TextEdit,
                    &crate::tr!(
                        "ed-render-queue-panel-level-a11y",
                        "Optional level path for headless run"
                    ),
                );
                changed |= r.changed();
                ui.end_row();
            });
    });

    if changed {
        ov.out = (!out.trim().is_empty()).then_some(out);
        ov.path = (!pattern.trim().is_empty()).then_some(pattern);
        ov.format = Some(format);
        ov.start = Some(start);
        ov.end = if whole { None } else { Some(end.max(start + 1)) };
        ov.width = Some(width);
        ov.height = Some(height);
        ov.fps = Some(fps);
        let lvl = if level.trim().is_empty() {
            None
        } else {
            Some(level)
        };
        actions.push(PanelAction::SetOverrides {
            index,
            name: Some(name),
            level: Some(lvl),
            overrides: ov,
        });
    }
}

fn draw_run_summary(ui: &mut egui::Ui, run: &RenderQueueRun) {
    let summary = run.summary_json();
    let done = summary["done"].as_u64().unwrap_or(0);
    let failed = summary["failed"].as_u64().unwrap_or(0);
    let cancelled = summary["cancelled"].as_u64().unwrap_or(0);
    let color = if failed > 0 {
        crate::theme::tone(ui.ctx(), crate::theme::Tone::Error, egui::Color32::LIGHT_RED)
    } else if run.state == QueueRunState::Cancelled {
        crate::theme::tone(ui.ctx(), crate::theme::Tone::Warn, egui::Color32::YELLOW)
    } else if run.state == QueueRunState::Finished {
        crate::theme::tone(ui.ctx(), crate::theme::Tone::Ok, egui::Color32::LIGHT_GREEN)
    } else {
        ui.visuals().selection.stroke.color
    };
    ui.colored_label(
        color,
        crate::tr!(
            "ed-render-queue-panel-summary-line",
            "Queue { $state }: { $done } done, { $failed } failed, { $cancelled } cancelled",
            state = run.state.name(),
            done = done,
            failed = failed,
            cancelled = cancelled
        ),
    );
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn parse_overrides(params: &Value, base: &RenderQueueOverrides) -> Result<RenderQueueOverrides, RpcError> {
    let mut ov = base.clone();
    let Some(obj) = params.as_object() else {
        return Ok(ov);
    };
    if let Some(v) = obj.get("out") {
        ov.out = match v {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            _ => return Err(RpcError::invalid_params("`out` must be a string or null")),
        };
    }
    if let Some(v) = obj.get("path") {
        ov.path = match v {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            _ => return Err(RpcError::invalid_params("`path` must be a string or null")),
        };
    }
    if let Some(v) = obj.get("format") {
        ov.format = match v {
            Value::Null => None,
            Value::String(s) => Some(s.clone()),
            _ => return Err(RpcError::invalid_params("`format` must be a string or null")),
        };
    }
    if let Some(v) = obj.get("start") {
        ov.start = match v {
            Value::Null => None,
            _ => Some(
                v.as_u64()
                    .ok_or_else(|| RpcError::invalid_params("`start` must be a whole number or null"))?,
            ),
        };
    }
    if let Some(v) = obj.get("end") {
        ov.end = match v {
            Value::Null => None,
            _ => Some(
                v.as_u64()
                    .ok_or_else(|| RpcError::invalid_params("`end` must be a whole number or null"))?,
            ),
        };
    }
    for (key, slot) in [
        ("width", &mut ov.width),
        ("height", &mut ov.height),
        ("fps", &mut ov.fps),
    ] {
        if let Some(v) = obj.get(key) {
            *slot = match v {
                Value::Null => None,
                _ => {
                    let n = v.as_u64().ok_or_else(|| {
                        RpcError::invalid_params(format!("`{key}` must be a whole number or null"))
                    })?;
                    let n = u32::try_from(n)
                        .map_err(|_| RpcError::invalid_params(format!("`{key}` is too large")))?;
                    Some(n)
                }
            };
        }
    }
    if let Some(bindings) = obj.get("bindings").and_then(Value::as_object) {
        let mut parsed = BTreeMap::new();
        for (target, val) in bindings {
            if let Some(name) = val.as_str() {
                parsed.insert(target.clone(), JobBinding::Name(name.to_string()));
            } else if let Some(guid) = val.get("guid").and_then(Value::as_str) {
                parsed.insert(target.clone(), JobBinding::Guid(guid.to_string()));
            } else if let Some(name) = val.get("name").and_then(Value::as_str) {
                parsed.insert(target.clone(), JobBinding::Name(name.to_string()));
            } else {
                return Err(RpcError::invalid_params(format!(
                    "binding `{target}` must be a string name or {{ name | guid }}"
                )));
            }
        }
        ov.bindings = parsed;
    }
    Ok(ov)
}

fn agent_render_queue_state(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    tick(world);
    Ok(world
        .get_resource_or_insert_with(RenderQueueState::default)
        .state_json())
}

fn agent_render_queue_load(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`path` (.render_queue.ron) is required"))?;
    load_queue(world, path).map_err(|e| e.rpc())
}

fn agent_render_queue_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params.get("path").and_then(Value::as_str);
    save_queue(world, path).map_err(|e| e.rpc())
}

fn agent_render_queue_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = params
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`op` is required"))?;
    match op {
        "add" => {
            let mut entry = if let Some(seq) = params.get("sequence").and_then(Value::as_str) {
                RenderQueueEntry::from_sequence(seq)
            } else if let Some(job) = params.get("job").and_then(Value::as_str) {
                RenderQueueEntry::from_job_file(job)
            } else {
                return Err(RpcError::invalid_params(
                    "`add` requires `sequence` (.seq.ron) or `job` (.render_job.ron)",
                ));
            };
            if let Some(name) = params.get("name").and_then(Value::as_str) {
                entry.name = name.to_string();
            }
            if let Some(enabled) = params.get("enabled").and_then(Value::as_bool) {
                entry.enabled = enabled;
            }
            if let Some(level) = params.get("level").and_then(Value::as_str) {
                entry.level = Some(level.to_string());
            }
            let ov_src = params.get("overrides").unwrap_or(params);
            entry.overrides = parse_overrides(ov_src, &entry.overrides)?;
            add_entry(world, entry).map_err(|e| e.rpc())?;
        }
        "remove" => {
            let idx = params
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::invalid_params("`index` is required"))?
                as usize;
            remove_entry(world, idx).map_err(|e| e.rpc())?;
        }
        "move" => {
            let from = params
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::invalid_params("`index` is required"))?
                as usize;
            let to = params
                .get("to")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::invalid_params("`to` is required"))? as usize;
            move_entry(world, from, to).map_err(|e| e.rpc())?;
        }
        "duplicate" => {
            let idx = params
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::invalid_params("`index` is required"))?
                as usize;
            duplicate_entry(world, idx).map_err(|e| e.rpc())?;
        }
        "set_enabled" => {
            let idx = params
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::invalid_params("`index` is required"))?
                as usize;
            let enabled = params
                .get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| RpcError::invalid_params("`enabled` (boolean) is required"))?;
            set_entry_enabled(world, idx, enabled).map_err(|e| e.rpc())?;
        }
        "set_overrides" => {
            let idx = params
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::invalid_params("`index` is required"))?
                as usize;
            let base = world
                .get_resource_or_insert_with(RenderQueueState::default)
                .queue
                .entries
                .get(idx)
                .cloned()
                .ok_or_else(|| {
                    QueuePanelError::new(
                        "render_queue_bad_index",
                        format!("entry index {idx} out of range"),
                    )
                    .rpc()
                })?;
            let ov_src = params.get("overrides").unwrap_or(params);
            let overrides = parse_overrides(ov_src, &base.overrides)?;
            let name = params.get("name").and_then(Value::as_str).map(str::to_string);
            let level = params.get("level").map(|v| v.as_str().map(str::to_string));
            set_entry_overrides(world, idx, name, level, overrides, None).map_err(|e| e.rpc())?;
        }
        "clear" => {
            let mut next = world
                .get_resource_or_insert_with(RenderQueueState::default)
                .queue
                .clone();
            next.entries.clear();
            commit_queue_edit(world, next, "Clear render queue", None).map_err(|e| e.rpc())?;
        }
        "set_name" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_params("`name` is required"))?;
            let mut next = world
                .get_resource_or_insert_with(RenderQueueState::default)
                .queue
                .clone();
            next.name = name.to_string();
            commit_queue_edit(world, next, "Rename render queue", None).map_err(|e| e.rpc())?;
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown render queue op `{other}` (expected add, remove, move, duplicate, set_enabled, set_overrides, clear, set_name)"
            )));
        }
    }
    Ok(world
        .get_resource_or_insert_with(RenderQueueState::default)
        .state_json())
}

fn agent_render_queue_start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let separate_process = params
        .get("separate_process")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            world
                .get_resource::<RenderQueueState>()
                .is_some_and(|s| s.separate_process)
        });
    let dry_run = params.get("dry_run").and_then(Value::as_bool) == Some(true);
    start_queue(world, separate_process, dry_run).map_err(|e| e.rpc())
}

fn agent_render_queue_cancel(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let cancelled = cancel_queue(world);
    let mut answer = world
        .get_resource_or_insert_with(RenderQueueState::default)
        .state_json();
    if let Some(obj) = answer.as_object_mut() {
        obj.insert("cancelled".into(), json!(cancelled));
    }
    Ok(answer)
}

/// JSON shape returned by the Render Queue state, edit, load and save methods.
const RENDER_QUEUE_STATE_RESULT: &str = "{ version, task, path, dirty, name, selected, separate_process, entries, run_state, jobs, summary, process_command, last_error }";

/// Registers the Render Queue editor agent methods (`editor.render_queue_*`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.render_queue_state",
                tool: "render_queue_state",
                description: "Read the Render Queue working copy, path, dirty flag, run state, per-job statuses, and summary.",
                params: &[],
                result: RENDER_QUEUE_STATE_RESULT,
                mutating: false,
                permission: Permission::Read,
            },
            agent_render_queue_state,
        ),
        (
            MethodSchema {
                name: "editor.render_queue_edit",
                tool: "render_queue_edit",
                description: "Edit the Render Queue working copy as one global UndoStack command (op: add, remove, move, duplicate, set_enabled, set_overrides, clear, set_name).",
                params: &[
                    ParamSchema {
                        name: "op",
                        kind: "string",
                        required: true,
                        description: "Operation: add, remove, move, duplicate, set_enabled, set_overrides, clear, or set_name.",
                    },
                    ParamSchema {
                        name: "sequence",
                        kind: "string",
                        required: false,
                        description: "Project-relative .seq.ron path (for op=add).",
                    },
                    ParamSchema {
                        name: "job",
                        kind: "string",
                        required: false,
                        description: "Project-relative .render_job.ron path (for op=add).",
                    },
                    ParamSchema {
                        name: "index",
                        kind: "number",
                        required: false,
                        description: "Zero-based entry index (remove, move, duplicate, set_enabled, set_overrides).",
                    },
                    ParamSchema {
                        name: "to",
                        kind: "number",
                        required: false,
                        description: "Target zero-based entry index (op=move).",
                    },
                    ParamSchema {
                        name: "enabled",
                        kind: "boolean",
                        required: false,
                        description: "Whether the job is enabled (add, set_enabled).",
                    },
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: false,
                        description: "Queue name (set_name) or entry label (add, set_overrides).",
                    },
                    ParamSchema {
                        name: "level",
                        kind: "string",
                        required: false,
                        description: "Optional project-relative level path for headless runs (add, set_overrides).",
                    },
                    ParamSchema {
                        name: "overrides",
                        kind: "object",
                        required: false,
                        description: "Per-entry override object ({ out, path, format, start, end, width, height, fps, bindings }).",
                    },
                ],
                result: RENDER_QUEUE_STATE_RESULT,
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_render_queue_edit,
        ),
        (
            MethodSchema {
                name: "editor.render_queue_load",
                tool: "render_queue_load",
                description: "Load a saved .render_queue.ron into the working copy (edits stay unsaved until editor.render_queue_save).",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative path ending in .render_queue.ron.",
                }],
                result: RENDER_QUEUE_STATE_RESULT,
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_render_queue_load,
        ),
        (
            MethodSchema {
                name: "editor.render_queue_save",
                tool: "render_queue_save",
                description: "Atomically save the Render Queue working copy to a project-relative .render_queue.ron.",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "Project-relative .render_queue.ron path (defaults to the loaded path).",
                }],
                result: RENDER_QUEUE_STATE_RESULT,
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_render_queue_save,
        ),
        (
            MethodSchema {
                name: "editor.render_queue_start",
                tool: "render_queue_start",
                description: "Run all enabled jobs in the Render Queue in order. Refuses empty queues, output path+pattern conflicts, and (in separate_process mode) unsaved assets.",
                params: &[
                    ParamSchema {
                        name: "separate_process",
                        kind: "boolean",
                        required: false,
                        description: "When true, require saved assets and prepare a headless CLI run instead of in-process rendering.",
                    },
                    ParamSchema {
                        name: "dry_run",
                        kind: "boolean",
                        required: false,
                        description: "Validate conflicts and unsaved assets without starting any render.",
                    },
                ],
                result: "{ task, run_state, jobs, summary } when a run starts; dry_run adds { dry_run, separate_process, enabled_jobs, command? }; separate_process also returns { command, run_state }",
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_render_queue_start,
        ),
        (
            MethodSchema {
                name: "editor.render_queue_cancel",
                tool: "render_queue_cancel",
                description: "Cancel the active Render Queue run at the next frame boundary and mark remaining queued jobs cancelled.",
                params: &[],
                result: "{ version, task, path, dirty, name, selected, separate_process, entries, run_state, jobs, summary, process_command, last_error, cancelled }",
                mutating: true,
                permission: Permission::EditScene,
            },
            agent_render_queue_cancel,
        ),
    ]
}
