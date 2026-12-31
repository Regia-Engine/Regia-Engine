// SPDX-License-Identifier: MPL-2.0
//! Duplicating assets and dropping them onto folders in the Content Browser (ADR-12736,
//! `docs/plans/editor-ui-v09.md` AST-01 and AST-02).
//!
//! - [`duplicate_assets`]: copies each asset into its own folder under the first free name
//!   (`rock.glb` → `rock-2.glb`). The copy gets a new asset id; its `.meta` keeps the importer
//!   and the import settings, and each sub-asset id is derived again from the new id. One undo
//!   step; the Content Browser selects the copies.
//! - [`transfer_assets`]: moves (references rewritten, as Rename / Move does) or copies assets
//!   into a folder. A name already taken there is a clash: nothing is written until the caller
//!   picks Replace, Keep both or Skip ([`ClashChoice`]). One undo step for the whole drop.
//! - [`begin_drop`] / [`transfer_window`]: an asset dropped on a folder row opens a small
//!   Move here / Copy here menu at the pointer (Ctrl or Cmd held at the drop picks Copy as the
//!   focused choice), then the clash prompt when a name is taken.
//!
//! Agent methods: `editor.duplicate_assets` and `editor.transfer_assets`
//! (`book/agents/content-browser.md`).

use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::{CommandGroup, EditorCommand, UndoStack};
use crate::content_actions::{ActionError, ContentSelection};
use crate::viewport_agent::Handler;

// ---------------------------------------------------------------------------
// Modes and choices
// ---------------------------------------------------------------------------

/// What a drop onto a folder does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransferMode {
    /// Move the assets (ids kept, references rewritten).
    Move,
    /// Copy the assets (each copy gets a new id).
    Copy,
}

impl TransferMode {
    /// The stable name (`move`, `copy`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Move => "move",
            Self::Copy => "copy",
        }
    }

    /// Parses a stable name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "move" => Some(Self::Move),
            "copy" => Some(Self::Copy),
            _ => None,
        }
    }
}

/// What to do when a name is already taken in the destination folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClashChoice {
    /// Remove the asset in the way (and its `.meta`); undo puts it back.
    Replace,
    /// Use the first free name (`rock-2.glb`).
    KeepBoth,
    /// Leave that asset where it is.
    Skip,
}

impl ClashChoice {
    /// The stable name (`replace`, `keep_both`, `skip`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Replace => "replace",
            Self::KeepBoth => "keep_both",
            Self::Skip => "skip",
        }
    }

    /// Parses a stable name.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "replace" => Some(Self::Replace),
            "keep_both" => Some(Self::KeepBoth),
            "skip" => Some(Self::Skip),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Outcomes
// ---------------------------------------------------------------------------

/// What happened to one asset of a duplicate or a drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRow {
    /// The asset asked for (project-relative).
    pub from: String,
    /// Where it went, when it went anywhere.
    pub to: Option<String>,
    /// `copied`, `moved`, `replaced` (moved or copied over a clash), `skipped` or `failed`.
    pub outcome: &'static str,
    /// Why it was skipped or failed, or how many references a move rewrote.
    pub note: String,
}

impl TransferRow {
    fn to_json(&self) -> Value {
        json!({ "from": self.from, "to": self.to, "outcome": self.outcome, "note": self.note })
    }
}

/// The result of [`duplicate_assets`] or [`transfer_assets`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransferOutcome {
    /// One row per asset asked for, in request order.
    pub rows: Vec<TransferRow>,
    /// Files whose references a move rewrote (project-relative, deduplicated).
    pub fixed_referencers: Vec<String>,
    /// The Content Browser's selection afterwards (the copies or the moved assets).
    pub selected: Vec<String>,
}

impl TransferOutcome {
    /// The agent's answer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "results": self.rows.iter().map(TransferRow::to_json).collect::<Vec<_>>(),
            "fixed_referencers": self.fixed_referencers,
            "selected": self.selected,
        })
    }

    /// A one-line toast for the panel.
    #[must_use]
    pub fn summary(&self) -> String {
        let count = |outcome: &str| self.rows.iter().filter(|r| r.outcome == outcome).count();
        let mut parts = Vec::new();
        for (outcome, label) in [
            ("copied", "copied"),
            ("moved", "moved"),
            ("replaced", "replaced"),
            ("skipped", "skipped"),
            ("failed", "failed"),
        ] {
            let n = count(outcome);
            if n > 0 {
                parts.push(format!("{n} {label}"));
            }
        }
        if !self.fixed_referencers.is_empty() {
            parts.push(format!(
                "{} reference file(s) updated",
                self.fixed_referencers.len()
            ));
        }
        if let Some(failed) = self.rows.iter().find(|r| r.outcome == "failed") {
            parts.push(format!("{}: {}", failed.from, failed.note));
        }
        parts.join(", ")
    }

    fn changed(&self) -> bool {
        self.rows
            .iter()
            .any(|r| matches!(r.outcome, "copied" | "moved" | "replaced"))
    }
}

// ---------------------------------------------------------------------------
// Names
// ---------------------------------------------------------------------------

/// Splits a file name into its stem and its full suffix: the suffix starts at the first `.`
/// that is not the first character (`arena.level.ron` → `arena` + `.level.ron`).
fn split_name(name: &str) -> (&str, &str) {
    match name.char_indices().skip(1).find(|(_, c)| *c == '.') {
        Some((at, _)) => name.split_at(at),
        None => (name, ""),
    }
}

/// Whether anything (a file, a folder, a dangling link) sits at `full` or at its `.meta`.
fn taken(full: &Path) -> bool {
    full.symlink_metadata().is_ok() || regia_asset::meta_path_for(full).symlink_metadata().is_ok()
}

/// The first free name for `name` in `folder` (project-relative): the stem without a trailing
/// `-<digits>`, then `-2`, `-3`, ... until neither the file nor its `.meta` exists.
fn free_name(root: &Path, folder: &str, name: &str) -> Option<String> {
    let (stem, suffix) = split_name(name);
    let base = match stem.rsplit_once('-') {
        Some((head, digits))
            if !head.is_empty() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => stem,
    };
    (2..100_000u32)
        .map(|n| format!("{folder}/{base}-{n}{suffix}"))
        .find(|rel| !taken(&root.join(rel)))
}

fn parent_folder(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("assets", |(folder, _)| folder)
}

fn file_name(rel: &str) -> &str {
    rel.rsplit('/').next().unwrap_or(rel)
}

// ---------------------------------------------------------------------------
// Files and their undo entry
// ---------------------------------------------------------------------------

/// Writes `bytes` to `path` atomically (temp file + rename).
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::atomic_write::guard_direct_write_io(path)?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.regia-copy.tmp"));
    regia_agent::confined_fs::write(&tmp, bytes)?;
    regia_agent::confined_fs::rename(&tmp, path)
}

/// One asset file and its `.meta` as bytes, so an undo entry can write it back or remove it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoredFile {
    full: PathBuf,
    bytes: Vec<u8>,
    meta: Option<Vec<u8>>,
}

impl StoredFile {
    /// Reads a file and its `.meta` (refuses folders and links).
    fn read(full: &Path) -> Result<Self, String> {
        let kind = full
            .symlink_metadata()
            .map_err(|e| format!("cannot read it: {e}"))?;
        if !kind.is_file() {
            return Err("only files are moved or copied here, not folders or links".into());
        }
        let bytes = regia_agent::confined_fs::read(full).map_err(|e| format!("cannot read it: {e}"))?;
        let meta_path = regia_asset::meta_path_for(full);
        let meta = match meta_path.symlink_metadata() {
            Ok(m) if !m.is_file() => return Err("only regular .meta files are supported".into()),
            Ok(_) => Some(
                regia_agent::confined_fs::read(&meta_path)
                    .map_err(|e| format!("cannot read its .meta: {e}"))?,
            ),
            Err(_) => None,
        };
        Ok(Self {
            full: full.to_path_buf(),
            bytes,
            meta,
        })
    }

    fn write(&self) -> std::io::Result<()> {
        if let Some(parent) = self.full.parent() {
            std::fs::create_dir_all(parent)?;
        }
        write_atomic(&self.full, &self.bytes)?;
        if let Some(meta) = &self.meta
            && let Err(e) = write_atomic(&regia_asset::meta_path_for(&self.full), meta)
        {
            let _ = std::fs::remove_file(&self.full);
            return Err(e);
        }
        Ok(())
    }

    fn remove(&self) -> std::io::Result<()> {
        // Before the `.meta` goes, so a refusal leaves the pair whole.
        crate::atomic_write::guard_remove(&self.full).map_err(std::io::Error::other)?;
        if self.meta.is_some() {
            std::fs::remove_file(regia_asset::meta_path_for(&self.full))?;
        }
        std::fs::remove_file(&self.full)
    }
}

/// File-only undo entry: files a duplicate or a copy wrote (`present` when applied) or a
/// replaced asset (absent when applied).
struct AssetFiles {
    label: String,
    files: Vec<StoredFile>,
    present_when_applied: bool,
    applied: bool,
}

impl AssetFiles {
    fn set(&self, present: bool) {
        for file in &self.files {
            let result = if present { file.write() } else { file.remove() };
            if let Err(e) = result {
                tracing::warn!(target: "regia_editor", "{} {}: {e}", self.label, file.full.display());
            }
        }
    }
}

impl EditorCommand for AssetFiles {
    fn apply(&mut self, world: &mut World) {
        if !self.applied {
            self.set(self.present_when_applied);
            self.applied = true;
        }
        crate::content_index::invalidate(world);
    }

    fn revert(&mut self, world: &mut World) {
        if self.applied {
            self.set(!self.present_when_applied);
            self.applied = false;
        }
        crate::content_index::invalidate(world);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }
}

/// The undo entry of one duplicate or drop: the group, then a Content Browser rescan (a move's
/// own entry does not rescan).
struct TransferUndo(CommandGroup);

impl EditorCommand for TransferUndo {
    fn apply(&mut self, world: &mut World) {
        self.0.apply(world);
        crate::content_index::invalidate(world);
    }

    fn revert(&mut self, world: &mut World) {
        self.0.revert(world);
        crate::content_index::invalidate(world);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        self.0.description()
    }
}

fn push_group(world: &mut World, group: CommandGroup) {
    if group.commands.is_empty() {
        return;
    }
    let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    stack.seal();
    stack.push(Box::new(TransferUndo(group)));
    stack.seal();
}

/// Copies `from_rel` to `to_rel` (both project-relative): the bytes as they are, and a `.meta`
/// with a new asset id (sub-asset ids derived from it again; importer and settings kept). A
/// `.meta` that does not parse refuses the copy, so no id is ever shared by two assets.
fn copy_one(root: &Path, from_rel: &str, to_rel: &str) -> Result<StoredFile, String> {
    let source = StoredFile::read(&root.join(from_rel))?;
    let meta = match &source.meta {
        None => None,
        Some(bytes) => {
            let mut meta = regia_asset::MetaSidecar::from_ron(bytes)
                .map_err(|e| format!("its .meta does not parse ({e}); nothing copied"))?;
            meta.id = regia_asset::AssetId::new_random();
            for sub in &mut meta.sub_assets {
                sub.id = regia_asset::AssetId::sub_asset(meta.id, &sub.path);
            }
            let text = meta
                .to_ron_string()
                .map_err(|e| format!("cannot write the copy's .meta ({e})"))?;
            Some(text.into_bytes())
        }
    };
    let copy = StoredFile {
        full: root.join(to_rel),
        bytes: source.bytes,
        meta,
    };
    copy.write().map_err(|e| format!("cannot write {to_rel}: {e}"))?;
    Ok(copy)
}

fn files_entry(label: String, file: StoredFile, present_when_applied: bool) -> Box<dyn EditorCommand> {
    Box::new(AssetFiles {
        label,
        files: vec![file],
        present_when_applied,
        applied: true,
    })
}

// ---------------------------------------------------------------------------
// Duplicate
// ---------------------------------------------------------------------------

/// Duplicates each asset next to itself under the first free name (AST-01). The copies get new
/// asset ids and keep the import settings; one undo step; the selection becomes the copies.
///
/// # Errors
/// `duplicate_empty` when `paths` is empty; `duplicate_failed` when no copy was written (the
/// rows say why).
pub fn duplicate_assets(
    world: &mut World,
    root: &Path,
    paths: &[String],
) -> Result<TransferOutcome, ActionError> {
    let _span = tracing::info_span!("content_copy::duplicate_assets", count = paths.len()).entered();
    if paths.is_empty() {
        return Err(ActionError::new("duplicate_empty", "nothing to duplicate"));
    }
    let mut out = TransferOutcome::default();
    let mut group = CommandGroup::new(if paths.len() == 1 {
        format!("Duplicate {}", paths[0])
    } else {
        format!("Duplicate {} assets", paths.len())
    });
    for path in paths {
        let target = free_name(root, parent_folder(path), file_name(path));
        let result = match target {
            None => Err("no free name in its folder".to_string()),
            Some(target) => copy_one(root, path, &target).map(|file| (target, file)),
        };
        match result {
            Ok((target, file)) => {
                group.push(files_entry(format!("Duplicate {path}"), file, true));
                out.selected.push(target.clone());
                out.rows.push(TransferRow {
                    from: path.clone(),
                    to: Some(target),
                    outcome: "copied",
                    note: String::new(),
                });
            }
            Err(note) => out.rows.push(TransferRow {
                from: path.clone(),
                to: None,
                outcome: "failed",
                note,
            }),
        }
    }
    finish(world, group, &mut out);
    if !out.changed() {
        return Err(ActionError::new(
            "duplicate_failed",
            format!("nothing was duplicated: {}", out.summary()),
        ));
    }
    Ok(out)
}

/// Pushes the undo entry, selects the results and rescans.
fn finish(world: &mut World, group: CommandGroup, out: &mut TransferOutcome) {
    push_group(world, group);
    if !out.selected.is_empty() {
        world
            .get_resource_or_insert_with(ContentSelection::default)
            .set(out.selected.clone());
    }
    crate::content_index::invalidate(world);
}

// ---------------------------------------------------------------------------
// Move or copy into a folder
// ---------------------------------------------------------------------------

/// The folder as a project-relative path (`assets` or `assets/...`), or `None` when it is not
/// an existing folder under `assets/`.
fn folder_rel(root: &Path, folder: &str) -> Option<String> {
    let folder = folder.trim().replace('\\', "/");
    let folder = folder.trim_end_matches('/');
    if folder != "assets" && !folder.starts_with("assets/") {
        return None;
    }
    if folder
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    root.join(folder)
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir())
        .then(|| folder.to_string())
}

/// The names already taken in `folder` for a drop of `paths`: `(from, to)` pairs. An asset
/// already in `folder` is never a clash: a copy there keeps both, a move there changes nothing.
#[must_use]
pub fn transfer_clashes(root: &Path, paths: &[String], folder: &str) -> Vec<(String, String)> {
    let folder = folder.trim_end_matches('/');
    paths
        .iter()
        .filter(|path| parent_folder(path) != folder)
        .map(|path| (path.clone(), format!("{folder}/{}", file_name(path))))
        .filter(|(_, to)| taken(&root.join(to)))
        .collect()
}

/// Moves or copies `paths` into `folder` (AST-02). A move keeps the ids and rewrites the
/// references; a copy gets new ids. When a name is taken and `clash` is `None`, nothing is
/// written and the error lists the clashes. One undo step; the selection becomes the results.
///
/// # Errors
/// `transfer_empty`, `transfer_bad_folder`, `transfer_clash` (with the clashing pairs, nothing
/// written) and `transfer_failed` (no asset was moved or copied; the rows say why).
pub fn transfer_assets(
    world: &mut World,
    root: &Path,
    paths: &[String],
    folder: &str,
    mode: TransferMode,
    clash: Option<ClashChoice>,
) -> Result<TransferOutcome, ActionError> {
    let _span = tracing::info_span!("content_copy::transfer_assets", count = paths.len()).entered();
    if paths.is_empty() {
        return Err(ActionError::new("transfer_empty", "nothing to move or copy"));
    }
    let Some(folder) = folder_rel(root, folder) else {
        return Err(ActionError::new(
            "transfer_bad_folder",
            format!("{folder:?} is not a folder under assets/"),
        ));
    };
    let clashes = transfer_clashes(root, paths, &folder);
    let Some(choice) = clash.or(clashes.is_empty().then_some(ClashChoice::KeepBoth)) else {
        let list: Vec<&str> = clashes.iter().map(|(_, to)| to.as_str()).collect();
        return Err(ActionError::new(
            "transfer_clash",
            format!(
                "{} name(s) already taken in {folder}: {}; choose replace, keep_both or skip (nothing was written)",
                clashes.len(),
                list.join(", ")
            ),
        ));
    };
    let verb = match mode {
        TransferMode::Move => "Move",
        TransferMode::Copy => "Copy",
    };
    let mut group = CommandGroup::new(format!("{verb} {} asset(s) to {folder}", paths.len()));
    let mut out = TransferOutcome::default();
    for path in paths {
        let row = transfer_one(root, path, &folder, mode, choice, &mut group, &mut out);
        if let Some(to) = &row.to {
            out.selected.push(to.clone());
            if mode == TransferMode::Move && matches!(row.outcome, "moved" | "replaced") {
                crate::extension::events::emit(
                    world,
                    crate::extension::events::EditorEvent::AssetMoved {
                        from: row.from.replace('\\', "/"),
                        to: to.replace('\\', "/"),
                    },
                );
            }
        }
        out.rows.push(row);
    }
    if !out.fixed_referencers.is_empty() {
        let rewritten = out.fixed_referencers.clone();
        crate::content_actions::follow_rewritten_files(world, root, &rewritten);
    }
    finish(world, group, &mut out);
    if !out.changed() && out.rows.iter().any(|r| r.outcome == "failed") {
        return Err(ActionError::new(
            "transfer_failed",
            format!("nothing was moved or copied: {}", out.summary()),
        ));
    }
    Ok(out)
}

fn failed(from: &str, note: impl Into<String>) -> TransferRow {
    TransferRow {
        from: from.to_string(),
        to: None,
        outcome: "failed",
        note: note.into(),
    }
}

fn skipped(from: &str, note: impl Into<String>) -> TransferRow {
    TransferRow {
        from: from.to_string(),
        to: None,
        outcome: "skipped",
        note: note.into(),
    }
}

fn transfer_one(
    root: &Path,
    path: &str,
    folder: &str,
    mode: TransferMode,
    choice: ClashChoice,
    group: &mut CommandGroup,
    out: &mut TransferOutcome,
) -> TransferRow {
    let full = root.join(path);
    if !full.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return failed(path, "it is not a file in the project");
    }
    let name = file_name(path);
    let same_folder = parent_folder(path) == folder;
    let mut target = format!("{folder}/{name}");
    let mut replaced = None;
    if same_folder {
        match mode {
            TransferMode::Move => return skipped(path, "already in this folder"),
            TransferMode::Copy => match free_name(root, folder, name) {
                Some(free) => target = free,
                None => return failed(path, "no free name in the folder"),
            },
        }
    } else if out.selected.contains(&target) {
        // An earlier asset of this same drop took the name: both are kept whatever the choice.
        match free_name(root, folder, name) {
            Some(free) => target = free,
            None => return failed(path, "no free name in the folder"),
        }
    } else if taken(&root.join(&target)) {
        match choice {
            ClashChoice::Skip => return skipped(path, format!("{target} already exists")),
            ClashChoice::KeepBoth => match free_name(root, folder, name) {
                Some(free) => target = free,
                None => return failed(path, "no free name in the folder"),
            },
            ClashChoice::Replace => {
                let stored = match StoredFile::read(&root.join(&target)) {
                    Ok(stored) => stored,
                    Err(e) => return failed(path, format!("cannot replace {target}: {e}")),
                };
                if let Err(e) = stored.remove() {
                    // A partial removal is put back before giving up.
                    let _ = stored.write();
                    return failed(path, format!("cannot replace {target}: {e}"));
                }
                replaced = Some(stored);
            }
        }
    }
    let result = match mode {
        TransferMode::Move => regia_asset::project_ops::move_asset(root, path, &target)
            .map(|moved| {
                let count = moved.fixed_referencers.len();
                for file in moved.fixed_referencers {
                    if !out.fixed_referencers.contains(&file) {
                        out.fixed_referencers.push(file);
                    }
                }
                let entry =
                    crate::content::MoveAsset::applied(root.to_path_buf(), path.to_string(), target.clone());
                (
                    Box::new(entry) as Box<dyn EditorCommand>,
                    format!("{count} reference(s) updated"),
                )
            })
            .map_err(|e| e.to_string()),
        TransferMode::Copy => copy_one(root, path, &target)
            .map(|file| (files_entry(format!("Copy {path}"), file, true), String::new())),
    };
    match result {
        Ok((entry, note)) => {
            let outcome = if let Some(stored) = replaced {
                group.push(files_entry(format!("Replace {target}"), stored, false));
                "replaced"
            } else if mode == TransferMode::Move {
                "moved"
            } else {
                "copied"
            };
            group.push(entry);
            TransferRow {
                from: path.to_string(),
                to: Some(target),
                outcome,
                note,
            }
        }
        Err(note) => {
            if let Some(stored) = replaced
                && let Err(e) = stored.write()
            {
                tracing::warn!(target: "regia_editor", "restore {target}: {e}");
            }
            failed(path, note)
        }
    }
}

// ---------------------------------------------------------------------------
// Panel: drop menu, clash prompt, Duplicate key
// ---------------------------------------------------------------------------

/// A drop onto a folder waiting for the Move here / Copy here choice, then for a clash choice.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct PendingTransfer {
    /// The assets (the selection when the dragged asset is part of it).
    pub paths: Vec<String>,
    /// The destination folder (`assets` or `assets/...`).
    pub folder: String,
    /// The choice focused first (Copy when Ctrl or Cmd was held at the drop).
    pub preferred: TransferMode,
    /// The chosen mode, once the menu was answered and clashes are waiting for a choice.
    pub chosen: Option<TransferMode>,
    /// The clashing `(from, to)` pairs of the chosen mode.
    pub clashes: Vec<(String, String)>,
    /// Where the menu opens (the drop point).
    pub at: egui::Pos2,
    focus_asked: bool,
}

/// Opens the drop menu for `dragged` dropped on `folder`. The drop carries the whole selection
/// when the dragged asset is selected; `copy` (Ctrl or Cmd held at the drop) focuses Copy here.
pub fn begin_drop(world: &mut World, dragged: &str, folder: &str, copy: bool, at: egui::Pos2) {
    let paths = match world.get_resource::<ContentSelection>() {
        Some(selection) if selection.contains(dragged) => selection.paths().to_vec(),
        _ => vec![dragged.to_string()],
    };
    world.insert_resource(PendingTransfer {
        paths,
        folder: folder.trim_end_matches('/').to_string(),
        preferred: if copy {
            TransferMode::Copy
        } else {
            TransferMode::Move
        },
        chosen: None,
        clashes: Vec::new(),
        at,
        focus_asked: false,
    });
}

/// The project root the panel and the agent share.
fn editor_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

/// Runs a mode chosen in the drop menu: no clash → the transfer runs; clashes → the prompt.
/// Answers the toast line when something ran.
pub fn choose_mode(world: &mut World, mut pending: PendingTransfer, mode: TransferMode) -> Option<String> {
    let root = editor_root(world)?;
    let clashes = transfer_clashes(&root, &pending.paths, &pending.folder);
    if clashes.is_empty() {
        return Some(toast_of(transfer_assets(
            world,
            &root,
            &pending.paths,
            &pending.folder,
            mode,
            None,
        )));
    }
    pending.chosen = Some(mode);
    pending.clashes = clashes;
    pending.focus_asked = false;
    world.insert_resource(pending);
    None
}

/// Runs the pending transfer with a clash choice; answers the toast line.
pub fn choose_clash(world: &mut World, pending: &PendingTransfer, choice: ClashChoice) -> Option<String> {
    let root = editor_root(world)?;
    let mode = pending.chosen.unwrap_or(pending.preferred);
    Some(toast_of(transfer_assets(
        world,
        &root,
        &pending.paths,
        &pending.folder,
        mode,
        Some(choice),
    )))
}

fn toast_of(result: Result<TransferOutcome, ActionError>) -> String {
    match result {
        Ok(outcome) => outcome.summary(),
        Err(error) => error.to_string(),
    }
}

/// The drop menu and the clash prompt, when a drop is pending. Enter takes the focused choice,
/// Escape cancels.
pub fn transfer_window(ctx: &egui::Context, world: &mut World, toast: &mut Option<String>) {
    let Some(mut pending) = world.remove_resource::<PendingTransfer>() else {
        return;
    };
    let _span = tracing::info_span!("content_copy::transfer_window").entered();
    let mut mode = None;
    let mut clash = None;
    let mut cancel = false;
    let count = pending.paths.len();
    let title = if pending.chosen.is_some() {
        tr!("ed-content-copy-names-taken", "Names already taken")
    } else {
        tr!("ed-content-copy-move-or-copy", "Move or copy")
    };
    egui::Window::new(title)
        .collapsible(false)
        .resizable(false)
        .default_pos(pending.at)
        .show(ctx, |ui| {
            cancel = ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            if pending.chosen.is_none() {
                ui.label(tr!(
                    "ed-content-copy-into-folder",
                    "{ $count ->\n    [one] { $count } asset into { $folder }\n   *[other] { $count } assets into { $folder }\n}",
                    count = count,
                    folder = pending.folder.clone()
                ));
                ui.horizontal(|ui| {
                    let move_here =
                        crate::agent_parity::action_button(ui, &crate::agent_parity::CONTENT_DROP_MOVE);
                    let copy_here =
                        crate::agent_parity::action_button(ui, &crate::agent_parity::CONTENT_DROP_COPY);
                    if !pending.focus_asked {
                        match pending.preferred {
                            TransferMode::Move => move_here.request_focus(),
                            TransferMode::Copy => copy_here.request_focus(),
                        }
                        pending.focus_asked = true;
                    }
                    if move_here.clicked() {
                        mode = Some(TransferMode::Move);
                    }
                    if copy_here.clicked() {
                        mode = Some(TransferMode::Copy);
                    }
                    cancel |=
                        crate::agent_parity::action_button(ui, &crate::agent_parity::CONTENT_ACTION_CANCEL)
                            .clicked();
                });
            } else {
                ui.label(tr!(
                    "ed-content-copy-taken-in-folder",
                    "{ $count ->\n    [one] { $count } name already taken in { $folder }:\n   *[other] { $count } names already taken in { $folder }:\n}",
                    count = pending.clashes.len(),
                    folder = pending.folder.clone()
                ));
                for (_, to) in pending.clashes.iter().take(8) {
                    ui.weak(file_name(to));
                }
                if pending.clashes.len() > 8 {
                    ui.weak(tr!(
                        "ed-content-copy-and-more",
                        "and { $count } more",
                        count = pending.clashes.len() - 8
                    ));
                }
                ui.horizontal(|ui| {
                    let replace =
                        crate::agent_parity::action_button(ui, &crate::agent_parity::CONTENT_CLASH_REPLACE);
                    let keep =
                        crate::agent_parity::action_button(ui, &crate::agent_parity::CONTENT_CLASH_KEEP_BOTH);
                    let skip =
                        crate::agent_parity::action_button(ui, &crate::agent_parity::CONTENT_CLASH_SKIP);
                    if !pending.focus_asked {
                        // Keep both loses nothing, so it is the focused choice.
                        keep.request_focus();
                        pending.focus_asked = true;
                    }
                    if replace.clicked() {
                        clash = Some(ClashChoice::Replace);
                    }
                    if keep.clicked() {
                        clash = Some(ClashChoice::KeepBoth);
                    }
                    if skip.clicked() {
                        clash = Some(ClashChoice::Skip);
                    }
                    cancel |=
                        crate::agent_parity::action_button(ui, &crate::agent_parity::CONTENT_ACTION_CANCEL)
                            .clicked();
                });
            }
        });
    if cancel {
        return;
    }
    if let Some(mode) = mode {
        if let Some(line) = choose_mode(world, pending, mode) {
            *toast = Some(line);
        }
        return;
    }
    if let Some(choice) = clash {
        if let Some(line) = choose_clash(world, &pending, choice) {
            *toast = Some(line);
        }
        return;
    }
    world.insert_resource(pending);
}

/// The frame the Content Browser last took Ctrl+D in (egui can run the panel twice a frame).
#[derive(Resource, Debug, Clone, Copy, Default)]
struct DuplicateKeyFrame(Option<u64>);

/// Ctrl+D (Cmd+D on macOS) duplicates the selection while `active` (the pointer is over the
/// asset area and nothing outside it has the keyboard) and no text field is focused. Answers
/// the toast line when it ran.
pub fn duplicate_key(ctx: &egui::Context, world: &mut World, active: bool) -> Option<String> {
    if !active || ctx.text_edit_focused() {
        return None;
    }
    let frame = ctx.cumulative_frame_nr();
    if world
        .get_resource::<DuplicateKeyFrame>()
        .is_some_and(|f| f.0 == Some(frame))
    {
        return None;
    }
    let pressed =
        ctx.input_mut(|i| crate::content_actions::consume_exact(i, egui::Modifiers::COMMAND, egui::Key::D));
    if !pressed {
        return None;
    }
    world.insert_resource(DuplicateKeyFrame(Some(frame)));
    let paths = world
        .get_resource::<ContentSelection>()
        .map(|s| s.paths().to_vec())
        .unwrap_or_default();
    let root = editor_root(world)?;
    Some(toast_of(duplicate_assets(world, &root, &paths)))
}

/// The paths a row's Duplicate acts on: the selection when the row is part of it, else the row.
#[must_use]
pub fn menu_paths(world: &World, row: &str) -> Vec<String> {
    match world.get_resource::<ContentSelection>() {
        Some(selection) if selection.contains(row) => selection.paths().to_vec(),
        _ => vec![row.to_string()],
    }
}

/// Duplicate from a menu: the copies, selected; answers the toast line.
pub fn duplicate_from_menu(world: &mut World, paths: &[String]) -> Option<String> {
    let root = editor_root(world)?;
    Some(toast_of(duplicate_assets(world, &root, paths)))
}

// ---------------------------------------------------------------------------
// Agent methods
// ---------------------------------------------------------------------------

const PATHS: ParamSchema = ParamSchema {
    name: "paths",
    kind: "array",
    required: true,
    description: "Project-relative asset paths under assets/.",
};

/// `editor.duplicate_assets` and `editor.transfer_assets`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.duplicate_assets",
                tool: "duplicate_assets",
                description: "Duplicates assets next to themselves under the first free name (rock.glb → \
                    rock-2.glb), as the Content Browser's Duplicate (Ctrl+D) does: each copy gets a new asset \
                    id and a .meta with the same importer and import settings. One undo step; the Content \
                    Browser selects the copies.",
                params: &[PATHS],
                result: "{ results: [{ from, to, outcome: copied|failed, note }], fixed_referencers: [], selected: [path] }",
                mutating: true,
                permission: Permission::Assets,
            },
            duplicate_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.transfer_assets",
                tool: "transfer_assets",
                description: "Moves or copies assets into a folder, as dropping them on a Content Browser folder \
                    does. A move keeps the ids and rewrites references (as editor.rename_asset); a copy gets new \
                    ids. A name already taken in the folder is refused with transfer_clash (data.clashes lists \
                    { from, to }) before anything is written, unless `clash` says what to do. \
                    One undo step; the Content Browser selects the results.",
                params: &[
                    PATHS,
                    ParamSchema {
                        name: "to",
                        kind: "string",
                        required: true,
                        description: "The destination folder: assets or assets/<folder>.",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "move (default) or copy.",
                    },
                    ParamSchema {
                        name: "clash",
                        kind: "string",
                        required: false,
                        description: "When a name is taken: replace (undo puts the old asset back), keep_both \
                            (first free name) or skip. Without it a clash refuses the whole call.",
                    },
                ],
                result: "{ mode, to, results: [{ from, to, outcome: moved|copied|replaced|skipped|failed, note }], \
                    fixed_referencers: [path], selected: [path] }",
                mutating: true,
                permission: Permission::Assets,
            },
            transfer_method as Handler,
        ),
    ]
}

fn duplicate_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = crate::content_actions::project_root(world)?;
    let paths = crate::content_actions::request_paths(&root, params)?;
    duplicate_assets(world, &root, &paths)
        .map(|outcome| outcome.to_json())
        .map_err(|e| e.to_rpc())
}

fn transfer_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let root = crate::content_actions::project_root(world)?;
    let paths = crate::content_actions::request_paths(&root, params)?;
    let to = params
        .get("to")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`to` (the destination folder under assets/) is required"))?;
    let to = to.replace('\\', "/");
    let to = to.trim_end_matches('/');
    // Below `assets` the agent's confinement runs first (`..`, absolute, symlinked: path_outside_project).
    let folder = if to == "assets" {
        "assets".to_string()
    } else {
        let full = crate::asset_ops_agent::assets_request_path(&root, "to", to)?;
        crate::content::slash_path(full.strip_prefix(&root).unwrap_or(&full))
    };
    let mode = match params.get("mode") {
        None | Some(Value::Null) => TransferMode::Move,
        Some(Value::String(text)) => TransferMode::parse(text).ok_or_else(|| {
            crate::asset_ops_agent::reasoned(
                "transfer_bad_mode",
                format!("unknown mode {text:?}: move or copy"),
            )
        })?,
        Some(_) => return Err(RpcError::invalid_params("mode must be a string (move or copy)")),
    };
    let clash = match params.get("clash") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(ClashChoice::parse(text).ok_or_else(|| {
            crate::asset_ops_agent::reasoned(
                "transfer_bad_clash",
                format!("unknown clash choice {text:?}: replace, keep_both or skip"),
            )
        })?),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "clash must be a string (replace, keep_both or skip)",
            ));
        }
    };
    if clash.is_none() {
        let clashes = transfer_clashes(&root, &paths, &folder);
        if !clashes.is_empty() && folder_rel(&root, &folder).is_some() {
            let mut error = ActionError::new(
                "transfer_clash",
                format!(
                    "{} name(s) already taken in {folder}; repeat with clash: replace, keep_both or skip (nothing was written)",
                    clashes.len()
                ),
            )
            .to_rpc();
            if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
                data.insert(
                    "clashes".into(),
                    json!(
                        clashes
                            .iter()
                            .map(|(from, to)| json!({ "from": from, "to": to }))
                            .collect::<Vec<_>>()
                    ),
                );
            }
            return Err(error);
        }
    }
    let outcome = transfer_assets(world, &root, &paths, &folder, mode, clash).map_err(|e| e.to_rpc())?;
    let mut value = outcome.to_json();
    if let Some(object) = value.as_object_mut() {
        object.insert("mode".into(), json!(mode.name()));
        object.insert("to".into(), json!(folder));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas_keys::test_input::{focused_name, frame, key};
    use regia_asset::{AssetId, MetaSidecar, SubAssetEntry};

    /// A scratch project (pid + counter, never the source tree) with the editor resources.
    fn project(label: &str) -> (World, PathBuf) {
        let root = regia_test_utils::unique_temp_dir(label);
        std::fs::create_dir_all(root.join("assets/props")).expect("assets");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        (world, root)
    }

    /// Writes `rel` with `bytes` and a `.meta` (importer settings and one sub-asset); answers
    /// the id.
    fn asset(root: &Path, rel: &str, bytes: &[u8]) -> AssetId {
        let full = root.join(rel);
        std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
        std::fs::write(&full, bytes).expect("asset");
        let id = AssetId::new_random();
        let mut meta = MetaSidecar::new("gltf", id);
        meta.settings = Some("{\"scale\":2.0}".into());
        meta.sub_assets.push(SubAssetEntry {
            path: "mesh/Body".into(),
            id: AssetId::sub_asset(id, "mesh/Body"),
            type_path: "regia_render::Mesh".into(),
        });
        std::fs::write(
            regia_asset::meta_path_for(&full),
            meta.to_ron_string().expect("meta"),
        )
        .expect("meta file");
        id
    }

    fn meta(root: &Path, rel: &str) -> Option<MetaSidecar> {
        let bytes = std::fs::read(regia_asset::meta_path_for(&root.join(rel))).ok()?;
        MetaSidecar::from_ron(&bytes).ok()
    }

    fn read(root: &Path, rel: &str) -> String {
        std::fs::read_to_string(root.join(rel)).unwrap_or_default()
    }

    fn selection(world: &World) -> Vec<String> {
        world
            .get_resource::<ContentSelection>()
            .map(|s| s.paths().to_vec())
            .unwrap_or_default()
    }

    fn undo(world: &mut World) -> bool {
        let mut stack = world.remove_resource::<UndoStack>().unwrap_or_default();
        let done = stack.undo(world);
        world.insert_resource(stack);
        done
    }

    fn redo(world: &mut World) -> bool {
        let mut stack = world.remove_resource::<UndoStack>().unwrap_or_default();
        let done = stack.redo(world);
        world.insert_resource(stack);
        done
    }

    /// Calls a method through the registered extension, as dispatch does.
    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        let mut extension = regia_agent::extension::AgentExtension::default();
        for (schema, handler) in methods().into_iter().chain(crate::content_actions::methods()) {
            extension.register(schema, handler);
        }
        let (_, handler) = extension
            .method(method)
            .unwrap_or_else(|| panic!("{method} is not registered"));
        handler(world, &params)
    }

    /// The `data.reason` of a refused call.
    fn reason(result: &Result<Value, RpcError>) -> String {
        match result {
            Ok(value) => panic!("expected an error, got {value}"),
            Err(error) => error
                .data
                .as_ref()
                .and_then(|data| data.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    #[test]
    fn names_take_the_first_free_number() {
        assert_eq!(split_name("arena.level.ron"), ("arena", ".level.ron"));
        assert_eq!(split_name(".hidden"), (".hidden", ""));
        assert_eq!(split_name("notes"), ("notes", ""));
        let root = regia_test_utils::unique_temp_dir("content-copy-names");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        assert_eq!(
            free_name(&root, "assets", "rock.glb").as_deref(),
            Some("assets/rock-2.glb")
        );
        std::fs::write(root.join("assets/rock-2.glb"), b"x").expect("taken");
        // A `.meta` alone also takes the name.
        std::fs::write(root.join("assets/rock-3.glb.meta"), b"x").expect("taken meta");
        assert_eq!(
            free_name(&root, "assets", "rock.glb").as_deref(),
            Some("assets/rock-4.glb")
        );
        assert_eq!(
            free_name(&root, "assets", "rock-2.glb").as_deref(),
            Some("assets/rock-4.glb")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-01: Duplicate makes copies with new ids next to the originals, keeps the import
    /// settings, is one undo step and selects the copies; Ctrl+D runs it from the panel.
    #[test]
    fn duplicate_makes_copies_with_new_ids_undo_and_selects_them() {
        let (mut world, root) = project("content-copy-duplicate");
        let rock = asset(&root, "assets/props/rock.glb", b"rock bytes");
        let tree = asset(&root, "assets/tree.glb", b"tree bytes");
        let paths = vec!["assets/props/rock.glb".to_string(), "assets/tree.glb".to_string()];
        let out = duplicate_assets(&mut world, &root, &paths).expect("duplicated");
        assert_eq!(out.selected, vec!["assets/props/rock-2.glb", "assets/tree-2.glb"]);
        assert_eq!(selection(&world), out.selected, "the browser selects the copies");
        assert_eq!(read(&root, "assets/props/rock-2.glb"), "rock bytes");
        for (copy, original) in [("assets/props/rock-2.glb", rock), ("assets/tree-2.glb", tree)] {
            let meta = meta(&root, copy).expect("the copy has its own .meta");
            assert_ne!(meta.id, original, "{copy} gets a new id");
            assert_eq!(meta.importer, "gltf", "importer kept");
            assert_eq!(
                meta.settings.as_deref(),
                Some("{\"scale\":2.0}"),
                "import settings kept"
            );
            assert_eq!(meta.sub_assets[0].id, AssetId::sub_asset(meta.id, "mesh/Body"));
            assert_ne!(meta.sub_assets[0].id, AssetId::sub_asset(original, "mesh/Body"));
        }
        assert_eq!(
            meta(&root, "assets/props/rock.glb").expect("original").id,
            rock,
            "original untouched"
        );
        let copy_id = meta(&root, "assets/props/rock-2.glb").expect("copy").id;
        // One undo removes both copies and their `.meta`; redo writes them back with the same ids.
        assert!(undo(&mut world));
        for copy in ["assets/props/rock-2.glb", "assets/tree-2.glb"] {
            assert!(!root.join(copy).exists(), "{copy} removed");
            assert!(
                !regia_asset::meta_path_for(&root.join(copy)).exists(),
                "{copy}.meta removed"
            );
        }
        assert!(root.join("assets/props/rock.glb").is_file(), "the original stays");
        assert!(!undo(&mut world), "one undo step");
        assert!(redo(&mut world));
        assert_eq!(meta(&root, "assets/props/rock-2.glb").expect("redo").id, copy_id);
        // Ctrl+D in the asset area duplicates the selection (the copies now): -3 next to -2.
        let ctx = egui::Context::default();
        let mut toast = None;
        frame(
            &ctx,
            [400.0, 300.0],
            vec![key(egui::Key::D, egui::Modifiers::COMMAND)],
            |ui| {
                if let Some(line) = duplicate_key(ui.ctx(), &mut world, true) {
                    toast = Some(line);
                }
            },
        );
        assert!(toast.is_some(), "Ctrl+D ran");
        assert!(
            root.join("assets/props/rock-3.glb").is_file(),
            "the selection was duplicated"
        );
        assert_eq!(
            selection(&world),
            vec!["assets/props/rock-3.glb", "assets/tree-3.glb"]
        );
        // Outside the asset area the key is left alone.
        frame(
            &ctx,
            [400.0, 300.0],
            vec![key(egui::Key::D, egui::Modifiers::COMMAND)],
            |ui| {
                assert!(duplicate_key(ui.ctx(), &mut world, false).is_none());
            },
        );
        assert!(!root.join("assets/props/rock-4.glb").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-01: `editor.duplicate_assets` does the same, with its refusals.
    #[test]
    fn duplicate_through_the_agent_and_refusals() {
        let (mut world, root) = project("content-copy-duplicate-agent");
        let id = asset(&root, "assets/arena.level.ron", b"(entities: [])");
        let out = call(
            &mut world,
            "editor.duplicate_assets",
            json!({ "paths": ["arena.level.ron"] }),
        )
        .expect("duplicated");
        assert_eq!(out["results"][0]["to"], "assets/arena-2.level.ron", "{out}");
        assert_eq!(out["results"][0]["outcome"], "copied", "{out}");
        assert_eq!(out["selected"], json!(["assets/arena-2.level.ron"]), "{out}");
        assert_ne!(meta(&root, "assets/arena-2.level.ron").expect("meta").id, id);
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.duplicate_assets",
                json!({ "paths": [] })
            )),
            "duplicate_empty"
        );
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.duplicate_assets",
                json!({ "paths": ["/etc/passwd"] })
            )),
            "path_outside_project"
        );
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.duplicate_assets",
                json!({ "paths": ["assets/gone.png"] })
            )),
            "duplicate_failed"
        );
        // A `.meta` that does not parse refuses the copy: no second asset with the same id.
        std::fs::write(root.join("assets/bad.png"), b"png").expect("bad");
        std::fs::write(root.join("assets/bad.png.meta"), b"not ron at all (").expect("bad meta");
        let result = call(
            &mut world,
            "editor.duplicate_assets",
            json!({ "paths": ["assets/bad.png"] }),
        );
        assert_eq!(reason(&result), "duplicate_failed");
        assert!(!root.join("assets/bad-2.png").exists(), "nothing written");
        // A folder is not duplicated.
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.duplicate_assets",
                json!({ "paths": ["assets/props"] })
            )),
            "duplicate_failed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-02: a move into a folder rewrites the references and is one undo step for the
    /// whole drop.
    #[test]
    fn transfer_move_is_one_undo_step_with_reference_fix_up() {
        let (mut world, root) = project("content-copy-move");
        let rock = asset(&root, "assets/rock.png", b"rock");
        asset(&root, "assets/bush.png", b"bush");
        let level = "(t: \"assets/rock.png\", u: \"assets/bush.png\")";
        std::fs::write(root.join("assets/arena.level.ron"), level).expect("level");
        let paths = vec!["assets/rock.png".to_string(), "assets/bush.png".to_string()];
        let out = transfer_assets(
            &mut world,
            &root,
            &paths,
            "assets/props",
            TransferMode::Move,
            None,
        )
        .expect("moved");
        assert_eq!(
            out.selected,
            vec!["assets/props/rock.png", "assets/props/bush.png"]
        );
        assert!(out.rows.iter().all(|r| r.outcome == "moved"), "{out:?}");
        assert_eq!(out.fixed_referencers, vec!["assets/arena.level.ron"]);
        assert_eq!(
            meta(&root, "assets/props/rock.png").expect("meta").id,
            rock,
            "a move keeps the id"
        );
        assert_eq!(
            read(&root, "assets/arena.level.ron"),
            "(t: \"assets/props/rock.png\", u: \"assets/props/bush.png\")"
        );
        assert_eq!(selection(&world), out.selected);
        // One undo puts both back and the references with them.
        assert!(undo(&mut world));
        assert!(root.join("assets/rock.png").is_file() && root.join("assets/bush.png").is_file());
        assert!(!root.join("assets/props/rock.png").exists());
        assert_eq!(read(&root, "assets/arena.level.ron"), level);
        assert!(!undo(&mut world), "one undo step");
        assert!(redo(&mut world));
        assert!(root.join("assets/props/bush.png").is_file());
        // A move into the folder it is already in changes nothing.
        let same = transfer_assets(
            &mut world,
            &root,
            &["assets/props/rock.png".to_string()],
            "assets/props",
            TransferMode::Move,
            None,
        )
        .expect("nothing to do");
        assert_eq!(same.rows[0].outcome, "skipped");
        // The agent method answers the same shape.
        let out = call(
            &mut world,
            "editor.transfer_assets",
            json!({ "paths": ["assets/props/rock.png"], "to": "assets" }),
        )
        .expect("moved back");
        assert_eq!(out["mode"], "move", "{out}");
        assert_eq!(out["to"], "assets", "{out}");
        assert_eq!(out["results"][0]["to"], "assets/rock.png", "{out}");
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.transfer_assets",
                json!({ "paths": [], "to": "assets" })
            )),
            "transfer_empty"
        );
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.transfer_assets",
                json!({ "paths": ["assets/rock.png"], "to": "assets/nowhere" })
            )),
            "transfer_bad_folder"
        );
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.transfer_assets",
                json!({ "paths": ["assets/rock.png"], "to": "../outside" })
            )),
            "path_outside_project"
        );
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.transfer_assets",
                json!({ "paths": ["assets/rock.png"], "to": "assets/props", "mode": "link" })
            )),
            "transfer_bad_mode"
        );
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.transfer_assets",
                json!({ "paths": ["assets/rock.png"], "to": "assets/props", "clash": "merge" })
            )),
            "transfer_bad_clash"
        );
        assert_eq!(
            reason(&call(
                &mut world,
                "editor.transfer_assets",
                json!({ "paths": ["assets/gone.png"], "to": "assets/props" })
            )),
            "transfer_failed"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-02: the copy mode duplicates into the folder (new id, original stays).
    #[test]
    fn transfer_copy_duplicates_into_the_folder() {
        let (mut world, root) = project("content-copy-copy");
        let rock = asset(&root, "assets/rock.png", b"rock");
        std::fs::write(root.join("assets/arena.level.ron"), "(t: \"assets/rock.png\")").expect("level");
        let out = call(
            &mut world,
            "editor.transfer_assets",
            json!({ "paths": ["assets/rock.png"], "to": "assets/props", "mode": "copy" }),
        )
        .expect("copied");
        assert_eq!(out["results"][0]["outcome"], "copied", "{out}");
        assert_eq!(out["selected"], json!(["assets/props/rock.png"]), "{out}");
        assert!(root.join("assets/rock.png").is_file(), "the original stays");
        assert_eq!(read(&root, "assets/props/rock.png"), "rock");
        assert_ne!(meta(&root, "assets/props/rock.png").expect("meta").id, rock);
        assert_eq!(
            read(&root, "assets/arena.level.ron"),
            "(t: \"assets/rock.png\")",
            "a copy rewrites nothing"
        );
        // A copy into the asset's own folder keeps both under the next free name.
        let out = transfer_assets(
            &mut world,
            &root,
            &["assets/rock.png".to_string()],
            "assets",
            TransferMode::Copy,
            None,
        )
        .expect("copied beside");
        assert_eq!(out.selected, vec!["assets/rock-2.png"]);
        assert!(undo(&mut world));
        assert!(!root.join("assets/rock-2.png").exists());
        assert!(undo(&mut world));
        assert!(!root.join("assets/props/rock.png").exists());
        assert!(root.join("assets/rock.png").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-02: a name clash refuses before anything is written; Skip, Keep both and Replace
    /// apply, and an undo of a Replace puts the replaced asset back.
    #[test]
    fn transfer_clash_asks_before_writing_and_choices_apply() {
        let (mut world, root) = project("content-copy-clash");
        let moving = asset(&root, "assets/rock.png", b"new rock");
        let staying = asset(&root, "assets/props/rock.png", b"old rock");
        asset(&root, "assets/bush.png", b"bush");
        let paths = vec!["assets/rock.png".to_string(), "assets/bush.png".to_string()];
        let refused = call(
            &mut world,
            "editor.transfer_assets",
            json!({ "paths": paths, "to": "assets/props" }),
        );
        assert_eq!(reason(&refused), "transfer_clash");
        let data = refused.expect_err("clash").data.expect("data");
        assert_eq!(
            data["clashes"],
            json!([{ "from": "assets/rock.png", "to": "assets/props/rock.png" }])
        );
        assert!(
            root.join("assets/bush.png").is_file(),
            "nothing written, not even the free name"
        );
        assert_eq!(read(&root, "assets/props/rock.png"), "old rock");
        assert!(world.get_resource::<UndoStack>().is_none(), "no undo entry");
        // Skip: the clashing asset stays, the rest moves.
        let out = transfer_assets(
            &mut world,
            &root,
            &paths,
            "assets/props",
            TransferMode::Move,
            Some(ClashChoice::Skip),
        )
        .expect("skip");
        assert_eq!(out.rows[0].outcome, "skipped");
        assert_eq!(out.rows[1].outcome, "moved");
        assert!(root.join("assets/rock.png").is_file());
        assert!(undo(&mut world));
        // Keep both: the next free name.
        let out = transfer_assets(
            &mut world,
            &root,
            &paths,
            "assets/props",
            TransferMode::Move,
            Some(ClashChoice::KeepBoth),
        )
        .expect("keep both");
        assert_eq!(out.rows[0].to.as_deref(), Some("assets/props/rock-2.png"));
        assert_eq!(read(&root, "assets/props/rock.png"), "old rock");
        assert_eq!(meta(&root, "assets/props/rock-2.png").expect("meta").id, moving);
        assert!(undo(&mut world));
        // Replace: the asset in the way goes, one undo brings it back with its own `.meta`.
        let out = transfer_assets(
            &mut world,
            &root,
            &paths,
            "assets/props",
            TransferMode::Move,
            Some(ClashChoice::Replace),
        )
        .expect("replace");
        assert_eq!(out.rows[0].outcome, "replaced");
        assert_eq!(read(&root, "assets/props/rock.png"), "new rock");
        assert_eq!(meta(&root, "assets/props/rock.png").expect("meta").id, moving);
        assert!(!root.join("assets/rock.png").exists());
        assert!(undo(&mut world));
        assert_eq!(read(&root, "assets/props/rock.png"), "old rock");
        assert_eq!(meta(&root, "assets/props/rock.png").expect("meta").id, staying);
        assert_eq!(read(&root, "assets/rock.png"), "new rock");
        assert_eq!(meta(&root, "assets/rock.png").expect("meta").id, moving);
        assert!(root.join("assets/bush.png").is_file());
        // Two assets of one drop share a name: the second never replaces the first.
        asset(&root, "assets/a/leaf.png", b"leaf a");
        asset(&root, "assets/b/leaf.png", b"leaf b");
        let leaves = vec!["assets/a/leaf.png".to_string(), "assets/b/leaf.png".to_string()];
        let out = transfer_assets(
            &mut world,
            &root,
            &leaves,
            "assets/props",
            TransferMode::Move,
            Some(ClashChoice::Replace),
        )
        .expect("same names");
        assert_eq!(
            out.selected,
            vec!["assets/props/leaf.png", "assets/props/leaf-2.png"]
        );
        assert_eq!(read(&root, "assets/props/leaf.png"), "leaf a");
        assert_eq!(read(&root, "assets/props/leaf-2.png"), "leaf b");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// AST-02: a drop on a folder opens the Move here / Copy here menu (the whole selection when
    /// the dragged asset is selected; Ctrl or Cmd focuses Copy here), then the clash prompt.
    #[test]
    fn drop_on_folder_opens_move_copy_menu_with_selection_and_modifier() {
        let (mut world, root) = project("content-copy-drop");
        asset(&root, "assets/rock.png", b"rock");
        asset(&root, "assets/bush.png", b"bush");
        asset(&root, "assets/tree.png", b"tree");
        world
            .get_resource_or_insert_with(ContentSelection::default)
            .set(["assets/rock.png".to_string(), "assets/bush.png".to_string()]);
        // The dragged asset is outside the selection: only it travels.
        begin_drop(
            &mut world,
            "assets/tree.png",
            "assets/props",
            false,
            egui::pos2(40.0, 40.0),
        );
        let pending = world.resource::<PendingTransfer>().clone();
        assert_eq!(pending.paths, vec!["assets/tree.png"]);
        assert_eq!(pending.preferred, TransferMode::Move);
        assert!(
            root.join("assets/tree.png").is_file(),
            "a drop alone writes nothing"
        );
        // Selected and Ctrl held: the selection, with Copy here focused.
        begin_drop(
            &mut world,
            "assets/rock.png",
            "assets/props",
            true,
            egui::pos2(40.0, 40.0),
        );
        let pending = world.resource::<PendingTransfer>().clone();
        assert_eq!(pending.paths, vec!["assets/rock.png", "assets/bush.png"]);
        assert_eq!(pending.preferred, TransferMode::Copy);
        let ctx = egui::Context::default();
        let mut toast = None;
        frame(&ctx, [800.0, 600.0], Vec::new(), |ui| {
            transfer_window(ui.ctx(), &mut world, &mut toast)
        });
        let update = frame(&ctx, [800.0, 600.0], Vec::new(), |ui| {
            transfer_window(ui.ctx(), &mut world, &mut toast);
        });
        assert_eq!(focused_name(&update).as_deref(), Some("Copy here"));
        // Enter takes the focused choice: both copied, originals stay.
        frame(
            &ctx,
            [800.0, 600.0],
            vec![key(egui::Key::Enter, egui::Modifiers::NONE)],
            |ui| {
                transfer_window(ui.ctx(), &mut world, &mut toast);
            },
        );
        assert!(toast.is_some(), "the copy ran");
        assert!(
            world.get_resource::<PendingTransfer>().is_none(),
            "the menu closed"
        );
        assert!(root.join("assets/props/rock.png").is_file() && root.join("assets/rock.png").is_file());
        assert_eq!(
            selection(&world),
            vec!["assets/props/rock.png", "assets/props/bush.png"]
        );
        // A move of the originals now clashes: the prompt waits with Keep both focused.
        world
            .get_resource_or_insert_with(ContentSelection::default)
            .set(["assets/rock.png".to_string()]);
        begin_drop(
            &mut world,
            "assets/rock.png",
            "assets/props",
            false,
            egui::pos2(40.0, 40.0),
        );
        let pending = world.resource::<PendingTransfer>().clone();
        world.remove_resource::<PendingTransfer>();
        assert!(
            choose_mode(&mut world, pending, TransferMode::Move).is_none(),
            "nothing ran yet"
        );
        let pending = world.resource::<PendingTransfer>().clone();
        assert_eq!(pending.chosen, Some(TransferMode::Move));
        assert_eq!(
            pending.clashes,
            vec![("assets/rock.png".to_string(), "assets/props/rock.png".to_string())]
        );
        assert!(
            root.join("assets/rock.png").is_file(),
            "the prompt writes nothing"
        );
        frame(&ctx, [800.0, 600.0], Vec::new(), |ui| {
            transfer_window(ui.ctx(), &mut world, &mut toast)
        });
        let update = frame(&ctx, [800.0, 600.0], Vec::new(), |ui| {
            transfer_window(ui.ctx(), &mut world, &mut toast);
        });
        assert_eq!(focused_name(&update).as_deref(), Some("Keep both"));
        // Escape cancels: nothing moves.
        frame(
            &ctx,
            [800.0, 600.0],
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
            |ui| {
                transfer_window(ui.ctx(), &mut world, &mut toast);
            },
        );
        assert!(world.get_resource::<PendingTransfer>().is_none());
        assert!(root.join("assets/rock.png").is_file());
        // The clash choice runs the move as one undo step.
        let line = choose_clash(&mut world, &pending, ClashChoice::KeepBoth).expect("ran");
        assert!(line.contains("1 moved"), "{line}");
        assert!(root.join("assets/props/rock-2.png").is_file());
        assert!(undo(&mut world));
        assert!(root.join("assets/rock.png").is_file());
        let _ = std::fs::remove_dir_all(&root);
    }
}
