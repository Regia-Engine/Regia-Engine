// SPDX-License-Identifier: MPL-2.0
//! Named layouts, workspaces, maximize and the full-screen viewport, and pane management
//! (`docs/specs/19-editor.md` § 2, the v0.6 parity addendum § 1.1-1.4, ADR-7753).
//!
//! - **Named layouts.** The dock arrangement saved under a name, one file per layout in the user
//!   config directory: `<config>/layouts/<name>.editor_layout.ron`, in the `editor_layout.ron` shape
//!   (version 4, [`crate::editor_layout::LayoutDoc`]), so no new format. Utility panel tabs save as
//!   `utility:<id>` and resolve on restore. A layout saved as a *workspace* is
//!   `<name>.workspace.editor_layout.ron`: the flag is the file name, the file itself is the same
//!   shape. Names are 1-64 ASCII letters, digits, spaces, `-` and `_` (so the suffix can never be
//!   part of a name), compared without case.
//! - **Workspaces and per-mode persistence.** A workspace is a layout, its panels and an optional
//!   tool mode: the built-in [`BUILT_IN_WORKSPACES`] (including Terrain and 2D tiles), live extension
//!   workspaces and the user's workspace layouts (`user:<name>`). Switching parks the shown dock
//!   under the workspace it leaves and shows the target's parked dock, else its saved per-mode
//!   override (`<config>/layouts/modes/<mode>.editor_layout.ron`), else its built-in or saved
//!   layout. Workspace mode overrides persist in `editor_prefs.ron` (`layout.workspace_modes`), and
//!   customized per-mode layouts persist in `<config>/layouts/modes/` across restarts (ADR-14111).
//!   Documents live in their editors' state, not in the tabs, so a switch never closes one.
//! - **Hidden slot recall.** Hiding or closing a panel (through a feature profile, the tab close
//!   button, the tab menu or `editor.layout_apply { hide }`) records its [`HiddenSlot`] (tab index,
//!   neighbors, collapsed split geometry or floating window rect) so showing it again puts it back
//!   in its exact old slot (ADR-14111).
//! - **Maximize.** `view.maximize_panel` (Ctrl+Space) shows one tab alone in the whole dock area and
//!   keeps the previous dock; the same command puts it back unchanged. `view.fullscreen_viewport`
//!   (F11) does the same for the Viewport and also hides the menu bar, toolbars and status bar.
//!   Escape leaves full screen, but while a play session runs Escape stops play first
//!   ([`escape_action_full`]).
//! - **Pane management.** Each tab group has a `+` button whose popup lists the group's tabs (pick one
//!   to focus it, which is also the overflow list of a crowded tab bar) and every panel to add; a
//!   tab's context menu has Replace with, Maximize, Join with neighbor and Swap with. Dragging an item over a tab for
//!   [`DWELL_FRAMES`] frames brings that tab forward.
//!
//! Agent surface: `editor.layout_list`, `editor.layout_save_named`, `editor.layout_apply_named`,
//! `editor.layout_delete`, `editor.workspace_list`, `editor.workspace_set`, `editor.maximize_panel`
//! `editor.panel_replace`, `editor.panel_move`, `editor.dock_targets`, `editor.layout_export` and
//! `editor.layout_import` (`book/agents/editor-layouts.md`; drop targets and Move to:
//! [`crate::dock_targets`]).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use egui_dock::{DockState, NodeIndex};
use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::editor_layout::{LayoutDoc, LayoutError, LayoutRequest, LayoutRequests, LayoutSnapshot};
use crate::shell::Panel;

/// The folder of named layouts, inside the user config directory.
pub const NAMED_LAYOUT_DIR: &str = "layouts";
/// The subfolder of per-mode layout overrides, inside the named layouts folder.
pub const MODE_LAYOUT_DIR: &str = "modes";
/// The file suffix of a named layout.
pub const LAYOUT_FILE_SUFFIX: &str = ".editor_layout.ron";
/// The file suffix of a named layout flagged as a workspace.
pub const WORKSPACE_FILE_SUFFIX: &str = ".workspace.editor_layout.ron";
/// The longest layout name, in characters.
pub const MAX_NAME_LEN: usize = 64;
/// The most named layouts the folder may hold.
pub const MAX_NAMED_LAYOUTS: usize = 256;
/// The id prefix of a user workspace (`user:<layout name>`).
pub const USER_WORKSPACE_PREFIX: &str = "user:";
/// The id prefix of the palette commands that switch workspace (`workspace.<id>`).
pub const WORKSPACE_COMMAND_PREFIX: &str = "workspace.";
/// The maximize command id (built-in shortcut Ctrl+Space, rebindable).
pub const MAXIMIZE_COMMAND: &str = "view.maximize_panel";
/// The full-screen viewport command id (built-in shortcut F11, rebindable).
pub const FULLSCREEN_COMMAND: &str = "view.fullscreen_viewport";
/// Frames an item must be dragged over a tab before the tab comes forward (frames, not wall
/// time, so a slow frame never switches early).
pub const DWELL_FRAMES: u64 = 30;
/// The workspace a session starts in.
pub const LEVEL_WORKSPACE: &str = "level";

// ---------------------------------------------------------------------------------------------
// Errors

/// Why a layout, workspace or pane request was refused. `code` is the agent error code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceError {
    /// Lowercase agent error code (listed in `book/agents/editor-layouts.md`).
    pub code: &'static str,
    /// What went wrong, for people.
    pub message: String,
}

impl WorkspaceError {
    pub(crate) fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The agent error.
    #[must_use]
    pub fn to_rpc(&self) -> RpcError {
        RpcError::new(INVALID_PARAMS, self.code, self.message.clone(), "")
    }
}

impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WorkspaceError {}

impl From<LayoutError> for WorkspaceError {
    fn from(err: LayoutError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// Named layouts

/// One named layout file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedLayout {
    /// Its name.
    pub name: String,
    /// Whether it is a user workspace.
    pub workspace: bool,
    /// The file.
    pub path: PathBuf,
}

/// Checks and trims a layout name: 1-[`MAX_NAME_LEN`] ASCII letters, digits, spaces, `-` and `_`.
///
/// # Errors
///
/// `bad_layout_name`.
pub fn check_layout_name(name: &str) -> Result<String, WorkspaceError> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_LEN {
        return Err(WorkspaceError::new(
            "bad_layout_name",
            format!("a layout name has 1 to {MAX_NAME_LEN} characters"),
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_'))
    {
        return Err(WorkspaceError::new(
            "bad_layout_name",
            format!("{name:?}: a layout name uses letters, digits, spaces, - and _ only"),
        ));
    }
    Ok(name.to_owned())
}

/// The named layout folder inside the user config directory `config_dir`.
#[must_use]
pub fn named_layout_dir(config_dir: &Path) -> PathBuf {
    config_dir.join(NAMED_LAYOUT_DIR)
}

/// The file of layout `name` (a checked name) in `dir`.
#[must_use]
pub fn named_layout_path(dir: &Path, name: &str, workspace: bool) -> PathBuf {
    let suffix = if workspace {
        WORKSPACE_FILE_SUFFIX
    } else {
        LAYOUT_FILE_SUFFIX
    };
    dir.join(format!("{name}{suffix}"))
}

/// The name and workspace flag a file name stands for (`None` for other files).
fn parse_file_name(file: &str) -> Option<(String, bool)> {
    let (stem, workspace) = match file.strip_suffix(WORKSPACE_FILE_SUFFIX) {
        Some(stem) => (stem, true),
        None => (file.strip_suffix(LAYOUT_FILE_SUFFIX)?, false),
    };
    // Only names this module could have written (a hand-made `a.b.editor_layout.ron` is ignored).
    check_layout_name(stem)
        .ok()
        .filter(|name| name == stem)
        .map(|name| (name, workspace))
}

/// Every named layout in `dir`, by name without case (a missing folder lists none). When a name
/// has both a plain and a workspace file, the workspace one wins.
#[must_use]
pub fn list_named_layouts(dir: &Path) -> Vec<NamedLayout> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<NamedLayout> = Vec::new();
    for entry in entries.flatten() {
        let file = entry.file_name();
        let Some((name, workspace)) = file.to_str().and_then(parse_file_name) else {
            continue;
        };
        match out.iter().position(|l| l.name.eq_ignore_ascii_case(&name)) {
            Some(i) => {
                if workspace && !out[i].workspace {
                    out[i] = NamedLayout {
                        name,
                        workspace,
                        path: entry.path(),
                    };
                }
            }
            None => out.push(NamedLayout {
                name,
                workspace,
                path: entry.path(),
            }),
        }
    }
    out.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then(a.name.cmp(&b.name))
    });
    out
}

/// The layout called `name` (without case), if saved.
#[must_use]
pub fn find_named_layout(dir: &Path, name: &str) -> Option<NamedLayout> {
    let name = name.trim();
    let all = list_named_layouts(dir);
    all.iter()
        .find(|l| l.name == name)
        .or_else(|| all.iter().find(|l| l.name.eq_ignore_ascii_case(name)))
        .cloned()
}

/// Saves `doc` as layout `name` (replacing a layout of that name, with either flag).
///
/// # Errors
///
/// `bad_layout_name`, `too_many_layouts`, `layout_newer` (a newer editor's file is in the way) or
/// `layout_io`.
pub fn save_named_layout(
    dir: &Path,
    name: &str,
    doc: &LayoutDoc,
    workspace: bool,
) -> Result<NamedLayout, WorkspaceError> {
    let name = check_layout_name(name)?;
    let same = files_named(dir, &name);
    if same.is_empty() && list_named_layouts(dir).len() >= MAX_NAMED_LAYOUTS {
        return Err(WorkspaceError::new(
            "too_many_layouts",
            format!("{MAX_NAMED_LAYOUTS} named layouts are saved; delete one first"),
        ));
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| WorkspaceError::new("layout_io", format!("cannot create {}: {e}", dir.display())))?;
    let path = named_layout_path(dir, &name, workspace);
    // Another spelling with the same flag is renamed onto the new one first, so a case-insensitive
    // file system never ends with the save deleted below.
    for old in same
        .iter()
        .filter(|old| old.workspace == workspace && old.path != path)
    {
        std::fs::rename(&old.path, &path).map_err(|e| {
            WorkspaceError::new("layout_io", format!("cannot rename {}: {e}", old.path.display()))
        })?;
    }
    crate::editor_layout::write_layout_file(&path, doc)?;
    // One file per name: the other flag's file goes.
    for old in same.iter().filter(|old| old.workspace != workspace) {
        remove_file(&old.path)?;
    }
    Ok(NamedLayout {
        name,
        workspace,
        path,
    })
}

/// Every layout file in `dir` whose name is `name` without case (both flags, every spelling).
fn files_named(dir: &Path, name: &str) -> Vec<NamedLayout> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let (found, workspace) = entry.file_name().to_str().and_then(parse_file_name)?;
            found.eq_ignore_ascii_case(name).then(|| NamedLayout {
                name: found,
                workspace,
                path: entry.path(),
            })
        })
        .collect()
}

fn remove_file(path: &Path) -> Result<(), WorkspaceError> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(WorkspaceError::new(
            "layout_io",
            format!("cannot remove {}: {e}", path.display()),
        )),
    }
}

fn not_found(name: &str) -> WorkspaceError {
    WorkspaceError::new("layout_not_found", format!("no layout is saved as {name:?}"))
}

/// Reads layout `name`.
///
/// # Errors
///
/// `layout_not_found`, or the file's `layout_*` error.
pub fn read_named_layout(dir: &Path, name: &str) -> Result<(NamedLayout, LayoutDoc), WorkspaceError> {
    let layout = find_named_layout(dir, name).ok_or_else(|| not_found(name))?;
    let doc = crate::editor_layout::read_layout_file(&layout.path)?.ok_or_else(|| not_found(name))?;
    Ok((layout, doc))
}

/// Renames layout `from` to `to`, keeping its flag and contents.
///
/// # Errors
///
/// `layout_not_found`, `bad_layout_name`, `layout_exists` (another layout has the new name) or
/// `layout_io`.
pub fn rename_named_layout(dir: &Path, from: &str, to: &str) -> Result<NamedLayout, WorkspaceError> {
    let old = find_named_layout(dir, from).ok_or_else(|| not_found(from))?;
    let to = check_layout_name(to)?;
    if let Some(other) = find_named_layout(dir, &to)
        && other.path != old.path
    {
        return Err(WorkspaceError::new(
            "layout_exists",
            format!("a layout is already saved as {:?}", other.name),
        ));
    }
    let path = named_layout_path(dir, &to, old.workspace);
    std::fs::rename(&old.path, &path).map_err(|e| {
        WorkspaceError::new("layout_io", format!("cannot rename {}: {e}", old.path.display()))
    })?;
    Ok(NamedLayout {
        name: to,
        workspace: old.workspace,
        path,
    })
}

/// Deletes layout `name`.
///
/// # Errors
///
/// `layout_not_found` or `layout_io`.
pub fn delete_named_layout(dir: &Path, name: &str) -> Result<NamedLayout, WorkspaceError> {
    let layout = find_named_layout(dir, name).ok_or_else(|| not_found(name))?;
    for file in files_named(dir, &layout.name) {
        remove_file(&file.path)?;
    }
    Ok(layout)
}

/// The file name an exported layout gets by default: the name and flag in the named-layout file
/// shape, so importing it elsewhere restores both.
#[must_use]
pub fn export_file_name(layout: &NamedLayout) -> String {
    let suffix = if layout.workspace {
        WORKSPACE_FILE_SUFFIX
    } else {
        LAYOUT_FILE_SUFFIX
    };
    format!("{}{suffix}", layout.name)
}

/// Writes layout `name` to the file `path` (atomically, in the same `editor_layout.ron` shape,
/// panel instances included), so another machine can [`import_layout_file`] it.
///
/// # Errors
///
/// `layout_not_found`, the stored file's `layout_*` error, `layout_newer` (a newer editor's file
/// is at `path`) or `layout_io`.
pub fn export_named_layout(dir: &Path, name: &str, path: &Path) -> Result<NamedLayout, WorkspaceError> {
    let (layout, doc) = read_named_layout(dir, name)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            WorkspaceError::new("layout_io", format!("cannot create {}: {e}", parent.display()))
        })?;
    }
    crate::editor_layout::write_layout_file(path, &doc)?;
    Ok(layout)
}

/// The layout name and workspace flag a file name suggests: a named-layout file name gives both,
/// any other file its stem without `.ron` (and `None` for the flag).
#[must_use]
pub fn import_name_of(path: &Path) -> (Option<String>, Option<bool>) {
    let Some(file) = path.file_name().and_then(|f| f.to_str()) else {
        return (None, None);
    };
    if let Some((name, workspace)) = parse_file_name(file) {
        return (Some(name), Some(workspace));
    }
    let stem = file
        .strip_suffix(LAYOUT_FILE_SUFFIX)
        .or_else(|| file.strip_suffix(".ron"))
        .unwrap_or(file);
    (check_layout_name(stem).ok(), None)
}

/// Saves the layout file at `path` as a named layout: under `name` (else the file's name) and as
/// a workspace when `workspace` (else as the file name says). The file is checked first: it must
/// read and build a dock, so a broken file never becomes a saved layout. An existing layout of the
/// name is kept unless `replace`.
///
/// # Errors
///
/// `layout_not_found` (no file at `path`), the file's `layout_*` error, `bad_layout_name`,
/// `layout_exists`, `too_many_layouts` or `layout_io`.
pub fn import_layout_file(
    dir: &Path,
    path: &Path,
    name: Option<&str>,
    workspace: Option<bool>,
    replace: bool,
) -> Result<NamedLayout, WorkspaceError> {
    let doc = crate::editor_layout::read_layout_file(path)?.ok_or_else(|| {
        WorkspaceError::new(
            "layout_not_found",
            format!("no layout file is at {}", path.display()),
        )
    })?;
    doc.to_dock()?;
    let (file_name, file_workspace) = import_name_of(path);
    let name = match name {
        Some(name) => name.to_owned(),
        None => file_name.ok_or_else(|| {
            WorkspaceError::new(
                "bad_layout_name",
                format!("{} does not name a layout; pass a name", path.display()),
            )
        })?,
    };
    let name = check_layout_name(&name)?;
    if !replace && let Some(existing) = find_named_layout(dir, &name) {
        return Err(WorkspaceError::new(
            "layout_exists",
            format!("a layout is already saved as {:?}", existing.name),
        ));
    }
    save_named_layout(dir, &name, &doc, workspace.or(file_workspace).unwrap_or(false))
}

/// The per-mode layout overrides folder inside the user config directory `config_dir`.
#[must_use]
pub fn mode_layout_dir(config_dir: &Path) -> PathBuf {
    named_layout_dir(config_dir).join(MODE_LAYOUT_DIR)
}

/// The saved layout override file for editor `mode` inside `config_dir`.
#[must_use]
pub fn mode_layout_path(config_dir: &Path, mode: EditorMode) -> PathBuf {
    mode_layout_dir(config_dir).join(format!("{}{LAYOUT_FILE_SUFFIX}", mode.id()))
}

/// The saved layout override file for a built-in World-mode workspace other than `level`.
fn workspace_override_path(config_dir: &Path, workspace_id: &str) -> Option<PathBuf> {
    if workspace_id == LEVEL_WORKSPACE || built_in_workspace(workspace_id).is_none() {
        return None;
    }
    Some(mode_layout_dir(config_dir).join(format!("ws_{workspace_id}{LAYOUT_FILE_SUFFIX}")))
}

/// The built-in workspace that declares `mode`, the only one that reads and writes the mode's
/// layout override file (`animation`, `ui`, `terrain`, `tiles2d`). Existing Modeling files have
/// read-only compatibility on built-in workspaces (ADR-14380). `None` for World, whose
/// built-in workspaces other than `level` keep `ws_<workspace>` files, and for a mode no built-in
/// workspace declares (ADR-14111).
#[must_use]
pub fn mode_layout_workspace(mode: EditorMode) -> Option<&'static str> {
    if mode == EditorMode::World {
        return None;
    }
    BUILT_IN_WORKSPACES
        .iter()
        .find(|w| w.mode == Some(mode))
        .map(|w| w.id)
}

/// The layout override file that belongs to `workspace_id` while its active mode is `mode`: the
/// mode's file for the built-in workspace that declares the mode, else (World mode) the
/// workspace's own file for a built-in workspace other than `level`. `level`, user and extension
/// workspaces own none: their dock comes from their
/// project layout or named-layout file, and their edits last for the session (ADR-14111).
fn workspace_layout_override_path(
    config_dir: &Path,
    workspace_id: &str,
    mode: EditorMode,
) -> Option<PathBuf> {
    if mode != EditorMode::World {
        return (mode_layout_workspace(mode) == Some(workspace_id))
            .then(|| mode_layout_path(config_dir, mode));
    }
    workspace_override_path(config_dir, workspace_id)
}

/// Reads a saved layout override file: `None` when it is absent or cannot be read (logged).
fn read_layout_override(path: &Path) -> Option<LayoutDoc> {
    match crate::editor_layout::read_layout_file(path) {
        Ok(doc) => doc,
        Err(err) => {
            tracing::warn!(target: "regia_editor", "{}: {err}", path.display());
            None
        }
    }
}

/// The layout override file a reset of the view in `world` deletes: the one that belongs to the
/// published workspace and mode (`workspace_layout_override_path`), when it exists.
#[must_use]
pub fn active_layout_override_file(world: &World) -> Option<PathBuf> {
    let status = world.get_resource::<ViewStatus>()?;
    let config = config_dir_of(world)?;
    let path = workspace_layout_override_path(&config, &status.workspace, status.mode)?;
    path.is_file().then_some(path)
}

/// Reads the persisted layout override for `mode`, if one is saved and readable.
#[must_use]
pub fn read_mode_layout(config_dir: &Path, mode: EditorMode) -> Option<LayoutDoc> {
    read_layout_override(&mode_layout_path(config_dir, mode))
}

/// The active view's workspace and mode as published ([`ViewStatus`]).
fn active_view(world: &World) -> ViewStatus {
    world.get_resource::<ViewStatus>().cloned().unwrap_or_default()
}

/// The file `editor.layout_save { scope: "mode" }` writes for the view in `world`: the active
/// mode's layout override, which only the built-in workspace declaring that mode reads.
///
/// # Errors
///
/// `bad_scope` in World mode, for a mode no built-in workspace declares, and on any other
/// workspace (its dock belongs to that workspace, not to the mode); `no_user_config` when the
/// editor keeps no per-user files.
pub fn mode_layout_save_file(world: &World) -> Result<PathBuf, RpcError> {
    let status = active_view(world);
    let modes = "`scope` is \"project\", \"user\" or \"mode\"; \"mode\" saves the layout of the workspace that declares the mode";
    if status.mode == EditorMode::World {
        return Err(bad("bad_scope", "World mode has no per-mode layout", modes));
    }
    let title = status.mode.title();
    let Some(owner) = mode_layout_workspace(status.mode) else {
        return Err(bad(
            "bad_scope",
            format!("{title} mode has no per-mode layout"),
            format!("no built-in workspace declares {title} mode"),
        ));
    };
    if status.workspace != owner {
        return Err(bad(
            "bad_scope",
            format!(
                "only the `{owner}` workspace has a per-mode {title} layout; the active workspace is `{}`",
                status.workspace
            ),
            format!("editor.workspace_set {{ \"id\": \"{owner}\" }} switches to it"),
        ));
    }
    let dir = config_dir_of(world).ok_or_else(|| {
        bad(
            "no_user_config",
            "this editor keeps no per-user files",
            "run the editor binary",
        )
    })?;
    Ok(mode_layout_path(&dir, status.mode))
}

/// Every editor mode that currently has a persisted layout override file in `config_dir`.
#[must_use]
pub fn list_mode_layout_overrides(config_dir: &Path) -> Vec<EditorMode> {
    EditorMode::ALL
        .iter()
        .copied()
        .filter(|mode| mode_layout_path(config_dir, *mode).is_file())
        .collect()
}

/// Validates and parses the JSON map stored in `layout.workspace_modes`.
pub(crate) fn validate_workspace_modes_json(text: &str) -> Result<BTreeMap<String, EditorMode>, String> {
    if text.trim().is_empty() {
        return Ok(BTreeMap::new());
    }
    let raw: BTreeMap<String, String> =
        serde_json::from_str(text).map_err(|e| format!("invalid JSON map: {e}"))?;
    let mut out = BTreeMap::new();
    for (workspace, mode_id) in raw {
        if workspace.trim().is_empty() || workspace.len() > 128 {
            return Err(format!("invalid workspace id {workspace:?}"));
        }
        let mode = EditorMode::from_id(&mode_id)
            .ok_or_else(|| format!("unknown mode id {mode_id:?} for workspace {workspace:?}"))?;
        out.insert(workspace, mode);
    }
    Ok(out)
}

fn format_workspace_modes_json(map: &BTreeMap<String, EditorMode>) -> String {
    if map.is_empty() {
        return String::new();
    }
    let raw: BTreeMap<&str, &'static str> = map.iter().map(|(k, v)| (k.as_str(), v.id())).collect();
    serde_json::to_string(&raw).unwrap_or_default()
}

fn read_workspace_modes_from_world(world: &World) -> BTreeMap<String, EditorMode> {
    if let Some(prefs) = world.get_resource::<crate::editor_prefs::EditorPreferences>() {
        let text = prefs.text(crate::editor_prefs::WORKSPACE_MODES_PREF);
        if !text.is_empty() {
            return validate_workspace_modes_json(&text).unwrap_or_default();
        }
        if world
            .get_resource::<crate::editor_prefs::PrefsStore>()
            .is_some_and(|s| s.loaded)
        {
            return BTreeMap::new();
        }
    }
    // Before the first frame's `sync_preferences`, read directly from `editor_prefs.ron` so
    // immediate agent calls (`editor.workspace_list`, `editor.workspace_set`) see persisted overrides.
    let Some(path) = world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .and_then(crate::editor_prefs::EditorConfigPaths::prefs_file)
    else {
        return BTreeMap::new();
    };
    match crate::editor_prefs::read_prefs_file(&path) {
        Ok(Some((prefs, _))) => {
            let text = prefs.text(crate::editor_prefs::WORKSPACE_MODES_PREF);
            validate_workspace_modes_json(&text).unwrap_or_default()
        }
        _ => BTreeMap::new(),
    }
}

/// Synchronizes persisted workspace mode overrides from `editor_prefs.ron` into the world's
/// workspace mode map whenever preferences load or change.
pub fn sync_workspace_modes(world: &mut World) {
    let pref_gen = world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map(crate::editor_prefs::EditorPreferences::generation);
    let loaded = world
        .get_resource::<crate::editor_prefs::PrefsStore>()
        .is_some_and(|s| s.loaded);
    let already_synced = world
        .get_resource::<WorkspaceModes>()
        .is_some_and(|m| m.synced_gen == Some((loaded, pref_gen)));
    if already_synced {
        return;
    }
    let persisted = read_workspace_modes_from_world(world);
    let mut modes = world.get_resource_or_insert_with(WorkspaceModes::default);
    if !modes.seeded {
        for (k, v) in persisted {
            modes.overrides.entry(k).or_insert(v);
        }
        modes.seeded = true;
    } else if loaded {
        // Preferences were explicitly edited or reset in this session (`editor.prefs_set/reset`).
        modes.overrides = persisted;
    }
    modes.synced_gen = Some((loaded, pref_gen));
}

fn default_mode_of(world: &World, id: &str) -> EditorMode {
    built_in_workspace(id)
        .and_then(|w| w.mode)
        .or_else(|| {
            id.strip_prefix("extension:").and_then(|ext_id| {
                crate::extension::context::live_workspaces(world)
                    .find(|(_, w)| w.id == ext_id)
                    .and_then(|(_, w)| w.mode)
            })
        })
        .unwrap_or_default()
}

fn persist_workspace_mode_override(world: &mut World, id: &str, mode: EditorMode) {
    if world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .is_some_and(|p| p.dir.is_some())
    {
        crate::editor_prefs::load_prefs(world);
    }
    sync_workspace_modes(world);
    let default_mode = default_mode_of(world, id);
    let updated = {
        let mut modes = world.get_resource_or_insert_with(WorkspaceModes::default);
        if mode == default_mode {
            modes.overrides.remove(id);
        } else {
            modes.overrides.insert(id.to_owned(), mode);
        }
        modes.seeded = true;
        modes.overrides.clone()
    };
    let encoded = format_workspace_modes_json(&updated);
    {
        let mut prefs = world.get_resource_or_insert_with(crate::editor_prefs::EditorPreferences::default);
        // The preference refuses a value past its size limit; the overrides then stay in memory
        // for this session only, which must not pass silently.
        if let Err(err) = prefs.set(
            crate::editor_prefs::WORKSPACE_MODES_PREF,
            &crate::editor_prefs::PrefValue::Text(encoded),
        ) {
            tracing::warn!(target: "regia_editor", "workspace mode overrides not stored: {err}");
        }
    }
    crate::editor_prefs::persist_prefs(world);
    let pref_gen = world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map(crate::editor_prefs::EditorPreferences::generation);
    let loaded = world
        .get_resource::<crate::editor_prefs::PrefsStore>()
        .is_some_and(|s| s.loaded);
    if let Some(mut modes) = world.get_resource_mut::<WorkspaceModes>() {
        modes.synced_gen = Some((loaded, pref_gen));
    }
}

/// The named layout folder of the world's user config (`None` when the editor keeps no per-user
/// files, as in most tests).
#[must_use]
pub fn layout_dir_of(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .and_then(|paths| paths.dir.as_deref().map(named_layout_dir))
}

fn config_dir_of(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::editor_prefs::EditorConfigPaths>()
        .and_then(|paths| paths.dir.clone())
}

// ---------------------------------------------------------------------------------------------
// Workspaces

/// The tool palette and toolbar a workspace activates (ADR-8197).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum EditorMode {
    /// General world editing.
    #[default]
    World,
    /// Terrain painting and terrain layers.
    Terrain,
    /// Two-dimensional tile painting.
    Tiles2d,
    /// Animation documents and graphs.
    Animation,
    /// In-game UI design.
    UiDesign,
    /// Polygon modeling of the open modeling document (spec 127 § 8, ADR-10879).
    Modeling,
}

impl EditorMode {
    /// Modes offered by the workspace switcher.
    pub const ALL: &[Self] = &[
        Self::World,
        Self::Terrain,
        Self::Tiles2d,
        Self::Animation,
        Self::UiDesign,
        Self::Modeling,
    ];

    /// Stable agent id.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::World => "world",
            Self::Terrain => "terrain",
            Self::Tiles2d => "tiles2d",
            Self::Animation => "animation",
            Self::UiDesign => "ui_design",
            Self::Modeling => "modeling",
        }
    }

    /// Parses a stable agent id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|mode| mode.id() == id)
    }

    /// User-facing mode name.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::World => "World",
            Self::Terrain => "Terrain",
            Self::Tiles2d => "2D tiles",
            Self::Animation => "Animation",
            Self::UiDesign => "UI design",
            Self::Modeling => "Modeling",
        }
    }

    /// Existing panels exposed by this mode's toolbar; the first is its primary palette.
    #[must_use]
    pub const fn panels(self) -> &'static [Panel] {
        match self {
            Self::World => &[
                Panel::Viewport,
                Panel::Outliner,
                Panel::Inspector,
                Panel::WorldSettings,
            ],
            Self::Terrain => &[Panel::Terrain, Panel::Layers, Panel::Biome],
            Self::Tiles2d => &[Panel::Mode2d, Panel::Content, Panel::Inspector],
            Self::Animation => &[
                Panel::AnimGraph,
                Panel::AnimClip,
                Panel::AnimSkeleton,
                Panel::Montage,
            ],
            Self::UiDesign => &[Panel::UiDesigner, Panel::UiInspector, Panel::UiAnim, Panel::Theme],
            Self::Modeling => &[Panel::Viewport],
        }
    }
}

#[derive(Resource, Default)]
struct WorkspaceModes {
    overrides: BTreeMap<String, EditorMode>,
    seeded: bool,
    synced_gen: Option<(bool, Option<u64>)>,
}

fn activate_mode(world: &mut World, mode: EditorMode) {
    // Leaving Modeling cancels a running gizmo drag (ADR-10879).
    crate::modeling::set_active(world, mode == EditorMode::Modeling);
    if mode != EditorMode::Terrain {
        crate::terrain_tool::end_stroke(world);
    }
    world
        .get_resource_or_insert_with(crate::terrain_tool::TerrainTool::default)
        .active = mode == EditorMode::Terrain;
    let mut tiles = world.get_resource_or_insert_with(crate::mode2d::Mode2d::default);
    let command = if mode != EditorMode::Tiles2d {
        tiles.end_stroke()
    } else {
        None
    };
    let entering = !tiles.active && mode == EditorMode::Tiles2d;
    tiles.active = mode == EditorMode::Tiles2d;
    tiles.pending_frame = tiles.active && (tiles.pending_frame || entering);
    if let Some(command) = command {
        let mut undo = world.get_resource_or_insert_with(crate::command::UndoStack::new);
        undo.push(Box::new(command));
        undo.seal();
    }
}

/// A built-in workspace: its dock is `[outliner | main over bottom | inspector]`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BuiltInWorkspace {
    /// Stable id (`editor.workspace_set { id }`, palette `workspace.<id>`).
    pub id: &'static str,
    /// The switcher's label.
    pub title: &'static str,
    /// What it is for, for tooltips.
    pub description: &'static str,
    /// The main tab group, the first one shown.
    pub main: &'static [Panel],
    /// The bottom tab group (empty for none).
    pub bottom: &'static [Panel],
    /// Whether switching to it also opens the profiler window.
    pub opens_profiler: bool,
    /// Default tool mode; absent selects World.
    pub mode: Option<EditorMode>,
}

impl BuiltInWorkspace {
    /// The switcher's label in the editor's language (`ed-workspace-<id>-title`, spec 126 § 5.2).
    #[must_use]
    pub fn title_text(&self) -> String {
        crate::l10n::table_text(
            &crate::l10n::table_key("ed-workspace", &format!("{}-title", self.id)),
            self.title,
        )
    }

    /// The tooltip in the editor's language (`ed-workspace-<id>-description`).
    #[must_use]
    pub fn description_text(&self) -> String {
        crate::l10n::table_text(
            &crate::l10n::table_key("ed-workspace", &format!("{}-description", self.id)),
            self.description,
        )
    }
}

/// The built-in workspaces, in switcher order. Level is the built-in layout itself.
pub const BUILT_IN_WORKSPACES: &[BuiltInWorkspace] = &[
    BuiltInWorkspace {
        id: LEVEL_WORKSPACE,
        title: "Level",
        description: "Level editing: the built-in layout",
        main: &[Panel::Viewport],
        bottom: &[],
        opens_profiler: false,
        mode: Some(EditorMode::World),
    },
    BuiltInWorkspace {
        id: "animation",
        title: "Animation",
        description: "Animation graphs, clips, skeletons, montages, motion matching and ragdolls",
        main: &[Panel::AnimGraph, Panel::Viewport],
        bottom: &[
            Panel::AnimClip,
            Panel::AnimSkeleton,
            Panel::Montage,
            Panel::MotionMatching,
            Panel::Ragdoll,
            Panel::Content,
            Panel::OutputLog,
        ],
        opens_profiler: false,
        mode: Some(EditorMode::Animation),
    },
    BuiltInWorkspace {
        id: "materials",
        title: "Materials",
        description: "Material graphs, material instances and look development",
        main: &[Panel::MaterialGraph, Panel::Viewport],
        bottom: &[Panel::Material, Panel::LookDev, Panel::Content, Panel::OutputLog],
        opens_profiler: false,
        mode: Some(EditorMode::World),
    },
    BuiltInWorkspace {
        id: "ui",
        title: "UI",
        description: "The in-game UI designer, its animations, inspector, theme and text tables",
        main: &[Panel::UiDesigner, Panel::Viewport],
        bottom: &[
            Panel::UiAnim,
            Panel::UiInspector,
            Panel::Theme,
            Panel::Localization,
            Panel::Content,
            Panel::OutputLog,
        ],
        opens_profiler: false,
        mode: Some(EditorMode::UiDesign),
    },
    BuiltInWorkspace {
        id: "world",
        title: "World",
        description: "Terrain, procedural graphs, the 2D tile mode, layers and world settings",
        main: &[Panel::Viewport],
        bottom: &[
            Panel::Terrain,
            Panel::ProcGraph,
            Panel::Mode2d,
            Panel::Layers,
            Panel::WorldSettings,
            Panel::Content,
            Panel::OutputLog,
        ],
        opens_profiler: false,
        mode: Some(EditorMode::World),
    },
    BuiltInWorkspace {
        id: "cinematics",
        title: "Cinematics",
        description: "Shots, sequence curves, cameras and video",
        main: &[Panel::Viewport],
        bottom: &[
            Panel::Shots,
            Panel::SeqCurves,
            Panel::RenderQueue,
            Panel::Cameras,
            Panel::Video,
            Panel::Content,
            Panel::OutputLog,
        ],
        opens_profiler: false,
        mode: Some(EditorMode::World),
    },
    BuiltInWorkspace {
        id: "debug",
        title: "Debug",
        description: "The profiler, the log, problems, tests and network state",
        main: &[Panel::Viewport],
        bottom: &[
            Panel::OutputLog,
            Panel::Problems,
            Panel::Tests,
            Panel::Net,
            Panel::SizeMap,
        ],
        opens_profiler: true,
        mode: Some(EditorMode::World),
    },
    BuiltInWorkspace {
        id: "terrain",
        title: "Terrain",
        description: "Terrain painting and layers",
        main: &[Panel::Viewport],
        bottom: &[Panel::Terrain, Panel::Layers, Panel::Content],
        opens_profiler: false,
        mode: Some(EditorMode::Terrain),
    },
    BuiltInWorkspace {
        id: "tiles2d",
        title: "2D tiles",
        description: "Two-dimensional tile painting",
        main: &[Panel::Viewport],
        bottom: &[Panel::Mode2d, Panel::Content],
        opens_profiler: false,
        mode: Some(EditorMode::Tiles2d),
    },
];

/// The built-in workspace `id`.
#[must_use]
pub fn built_in_workspace(id: &str) -> Option<&'static BuiltInWorkspace> {
    BUILT_IN_WORKSPACES.iter().find(|w| w.id == id)
}

impl BuiltInWorkspace {
    /// Every panel the workspace's dock opens.
    #[must_use]
    pub fn panels(&self) -> Vec<Panel> {
        if self.id == LEVEL_WORKSPACE {
            return crate::editor_layout::default_dock()
                .iter_all_tabs()
                .map(|(_, tab)| *tab)
                .collect();
        }
        let mut out = vec![Panel::Outliner, Panel::Inspector];
        out.extend_from_slice(self.main);
        out.extend_from_slice(self.bottom);
        out
    }

    /// The workspace's dock as first shown.
    #[must_use]
    pub fn dock(&self) -> DockState<Panel> {
        if self.id == LEVEL_WORKSPACE {
            return crate::editor_layout::default_dock();
        }
        let mut dock = DockState::new(self.main.to_vec());
        let tree = dock.main_surface_mut();
        // The splits return [old, new]; `fraction` is the left/top child's share (as the
        // built-in layout).
        let [center, _outliner] = tree.split_left(NodeIndex::root(), 0.17, vec![Panel::Outliner]);
        let [center, _inspector] = tree.split_right(center, 0.76, vec![Panel::Inspector]);
        if !self.bottom.is_empty() {
            let _ = tree.split_below(center, 0.62, self.bottom.to_vec());
        }
        dock
    }
}

/// One entry of the workspace switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEntry {
    /// The id (`level`, ..., or `user:<name>`).
    pub id: String,
    /// The label.
    pub title: String,
    /// Built in, or the user's.
    pub built_in: bool,
    /// Effective tool mode for this session.
    pub mode: EditorMode,
    /// Registering extension id, when supplied by an extension.
    pub extension: Option<String>,
}

/// The switcher label of a workspace id, without listing the layouts folder: a built-in's title in
/// the editor's language ([`BuiltInWorkspace::title_text`]), a user workspace's name
/// (`user:<name>`, the user's text, never translated), else the id itself. In English it matches
/// [`workspace_entries`]' `title` for every id it lists; the agent's `editor.workspace_list` keeps
/// that English `title` (spec 126 § 3.2).
#[must_use]
pub fn workspace_label(id: &str) -> String {
    BUILT_IN_WORKSPACES
        .iter()
        .find(|w| w.id == id)
        .map(BuiltInWorkspace::title_text)
        .or_else(|| id.strip_prefix(USER_WORKSPACE_PREFIX).map(str::to_owned))
        .unwrap_or_else(|| id.to_owned())
}

/// The built-in workspaces, then the user's workspace layouts in `dir`.
#[must_use]
pub fn workspace_entries(dir: Option<&Path>) -> Vec<WorkspaceEntry> {
    let mut out: Vec<WorkspaceEntry> = BUILT_IN_WORKSPACES
        .iter()
        .map(|w| WorkspaceEntry {
            id: w.id.to_owned(),
            title: w.title.to_owned(),
            built_in: true,
            mode: w.mode.unwrap_or_default(),
            extension: None,
        })
        .collect();
    if let Some(dir) = dir {
        out.extend(
            list_named_layouts(dir)
                .into_iter()
                .filter(|l| l.workspace)
                .map(|l| WorkspaceEntry {
                    id: format!("{USER_WORKSPACE_PREFIX}{}", l.name),
                    title: l.name,
                    built_in: false,
                    mode: EditorMode::World,
                    extension: None,
                }),
        );
    }
    out
}

/// Workspaces currently available in `world`, including live extension registrations and
/// persisted mode overrides. User files are read only when this list is requested.
#[must_use]
pub fn workspace_entries_in(world: &World) -> Vec<WorkspaceEntry> {
    let dir = layout_dir_of(world);
    let mut entries = workspace_entries(dir.as_deref());
    entries.extend(
        crate::extension::context::live_workspaces(world).map(|(owner, desc)| WorkspaceEntry {
            id: format!("extension:{}", desc.id),
            title: desc.title.clone(),
            built_in: false,
            mode: desc.mode.unwrap_or_default(),
            extension: Some(owner.to_owned()),
        }),
    );
    let overrides = effective_workspace_modes(world);
    for entry in &mut entries {
        if let Some(mode) = overrides.get(&entry.id) {
            entry.mode = *mode;
        }
    }
    entries
}

fn effective_workspace_modes(world: &World) -> BTreeMap<String, EditorMode> {
    let mut map = read_workspace_modes_from_world(world);
    if let Some(live) = world.get_resource::<WorkspaceModes>() {
        if live.seeded {
            return live.overrides.clone();
        }
        for (k, v) in &live.overrides {
            map.insert(k.clone(), *v);
        }
    }
    map
}

fn workspace_mode(world: &World, id: &str) -> EditorMode {
    effective_workspace_modes(world)
        .get(id)
        .copied()
        .unwrap_or_else(|| default_mode_of(world, id))
}

// ---------------------------------------------------------------------------------------------
// Requests and the shell's view state

/// A dock view action for the shell's next frame (GUI controls, palette commands, keys and agent
/// methods all queue these, so every route runs the same code).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewRequest {
    /// Switch workspace (`level`, ..., `user:<name>`).
    SetWorkspace(String),
    /// Switch workspace and remember a session-local tool mode override.
    SetWorkspaceMode {
        /// Workspace id.
        id: String,
        /// The tool mode to activate.
        mode: EditorMode,
    },
    /// Merge the source area into a neighboring tab stack.
    Join {
        /// Any tab in the source area.
        from: Panel,
        /// Any tab in the destination area.
        into: Panel,
    },
    /// Exchange the complete tab stacks of two areas.
    Swap {
        /// Any tab in the first area.
        from: Panel,
        /// Any tab in the second area.
        other: Panel,
    },
    /// Maximize a tab, or restore when one is maximized. `None` takes the focused tab group's
    /// shown tab (the Ctrl+Space key path passes the hovered group's tab as `Some`).
    ToggleMaximize(Option<Panel>),
    /// Enter or leave the full-screen viewport.
    ToggleFullscreen,
    /// Leave the full-screen viewport (Escape); nothing when not in it.
    LeaveFullscreen,
    /// Add `panel` to the tab group holding `near` (the focused group when `None`), moving it when
    /// it is open elsewhere.
    AddTab {
        /// The panel to add.
        panel: Panel,
        /// A tab of the target group.
        near: Option<Panel>,
    },
    /// Put `to` in place of the tab `from`.
    Replace {
        /// The tab replaced.
        from: Panel,
        /// The panel shown instead.
        to: Panel,
    },
    /// Bring an open tab forward.
    Focus(Panel),
    /// Move the tab `panel` to another tab group or a new floating window, when the destination's
    /// dock zone accepts it (`crate::dock_targets::check_move`).
    Move {
        /// The tab moved.
        panel: Panel,
        /// Where it goes.
        to: crate::dock_targets::MoveTarget,
    },
}

/// Queued [`ViewRequest`]s (the shell drains them each frame).
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewRequests {
    /// In arrival order.
    pub pending: Vec<ViewRequest>,
}

impl ViewRequests {
    /// Queues `request` in `world`.
    pub fn push(world: &mut World, request: ViewRequest) {
        world
            .get_resource_or_insert_with(Self::default)
            .pending
            .push(request);
    }
}

/// The dock view state the shell publishes when it changes (for agents, menus and the toolbar).
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct ViewStatus {
    /// The current workspace id.
    pub workspace: String,
    /// Active workspace tool mode.
    pub mode: EditorMode,
    /// The maximized tab's panel id, if one is.
    pub maximized: Option<&'static str>,
    /// Whether the full-screen viewport shows (the editor chrome is hidden).
    pub fullscreen: bool,
    /// Workspaces with a parked dock this session.
    pub parked: Vec<String>,
}

impl Default for ViewStatus {
    fn default() -> Self {
        Self {
            workspace: LEVEL_WORKSPACE.to_owned(),
            mode: EditorMode::World,
            maximized: None,
            fullscreen: false,
            parked: Vec::new(),
        }
    }
}

/// A maximized tab and the dock it replaced.
#[derive(Debug, Clone)]
struct Maximized {
    saved: DockState<Panel>,
    rects: crate::editor_layout::WindowRects,
    panel: Panel,
    fullscreen: bool,
}

/// Where a hidden or closed panel tab lived in the dock, so showing it again restores its exact
/// slot (tab index and neighbors, collapsed split side/fraction, or floating window; ADR-14111).
#[derive(Debug, Clone)]
pub struct HiddenSlot {
    /// Tab index within its leaf when hidden.
    pub tab_index: usize,
    /// Whether this tab was the active tab of its leaf when hidden.
    pub was_active: bool,
    /// Tabs that sat before this tab in the same leaf (left to right).
    pub before: Vec<Panel>,
    /// Tabs that sat after this tab in the same leaf (left to right).
    pub after: Vec<Panel>,
    /// Where the leaf sat if removing this tab emptied its leaf.
    pub collapsed: Option<CollapsedLeaf>,
}

/// How an emptied leaf sat in the dock before its last tab was removed.
#[derive(Debug, Clone)]
pub enum CollapsedLeaf {
    /// A split on the main surface: this leaf sat on one side and `sibling_tabs` lived in the other.
    Split {
        /// Horizontal or vertical split.
        axis: crate::editor_layout::SplitAxis,
        /// `true` when the hidden leaf was the first (left or top) child.
        first: bool,
        /// The split fraction (first child's share, 0..1).
        fraction: f32,
        /// Tabs that lived in the sibling subtree at the moment of collapse.
        sibling_tabs: Vec<Panel>,
    },
    /// A floating window whose last tab was removed, with its last known rectangle.
    Floating {
        /// `(x, y, width, height)` in logical points, when known.
        rect: Option<(f32, f32, f32, f32)>,
    },
}

/// Exact main-surface binary tree preserving every `Panel` variant (including extension, utility
/// and game tabs) for split reconstruction on arbitrary subtrees.
enum DockTree {
    Leaf {
        tabs: Vec<Panel>,
        active: usize,
    },
    Split {
        axis: crate::editor_layout::SplitAxis,
        fraction: f32,
        first: Box<DockTree>,
        second: Box<DockTree>,
    },
}

impl DockTree {
    fn from_tree(tree: &egui_dock::Tree<Panel>, index: NodeIndex) -> Option<Self> {
        if index.0 >= tree.len() {
            return None;
        }
        match &tree[index] {
            egui_dock::Node::Empty => None,
            egui_dock::Node::Leaf(leaf) => (!leaf.tabs.is_empty()).then(|| Self::Leaf {
                tabs: leaf.tabs.clone(),
                active: leaf.active.0.min(leaf.tabs.len().saturating_sub(1)),
            }),
            egui_dock::Node::Horizontal(split) | egui_dock::Node::Vertical(split) => {
                let axis = if matches!(tree[index], egui_dock::Node::Horizontal(_)) {
                    crate::editor_layout::SplitAxis::Horizontal
                } else {
                    crate::editor_layout::SplitAxis::Vertical
                };
                let first = Self::from_tree(tree, index.left());
                let second = Self::from_tree(tree, index.right());
                match (first, second) {
                    (Some(a), Some(b)) => Some(Self::Split {
                        axis,
                        fraction: split.fraction,
                        first: Box::new(a),
                        second: Box::new(b),
                    }),
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                }
            }
        }
    }

    fn first_tabs(&self) -> &[Panel] {
        match self {
            Self::Leaf { tabs, .. } => tabs,
            Self::Split { first, .. } => first.first_tabs(),
        }
    }

    fn count_matching(&self, targets: &[Panel]) -> usize {
        match self {
            Self::Leaf { tabs, .. } => tabs.iter().filter(|t| targets.contains(t)).count(),
            Self::Split { first, second, .. } => {
                first.count_matching(targets) + second.count_matching(targets)
            }
        }
    }

    /// Splits the lowest common ancestor of all present `targets` so `panel` returns to its exact
    /// side and fraction of that subtree.
    fn split_lca(
        self,
        targets: &[Panel],
        panel: Panel,
        axis: crate::editor_layout::SplitAxis,
        first_side: bool,
        fraction: f32,
    ) -> (Self, bool) {
        let total = self.count_matching(targets);
        if total == 0 {
            return (self, false);
        }
        match self {
            Self::Split {
                axis: node_axis,
                fraction: node_fraction,
                first,
                second,
            } => {
                if first.count_matching(targets) == total {
                    let (next_first, placed) = first.split_lca(targets, panel, axis, first_side, fraction);
                    (
                        Self::Split {
                            axis: node_axis,
                            fraction: node_fraction,
                            first: Box::new(next_first),
                            second,
                        },
                        placed,
                    )
                } else if second.count_matching(targets) == total {
                    let (next_second, placed) = second.split_lca(targets, panel, axis, first_side, fraction);
                    (
                        Self::Split {
                            axis: node_axis,
                            fraction: node_fraction,
                            first,
                            second: Box::new(next_second),
                        },
                        placed,
                    )
                } else {
                    let subtree = Self::Split {
                        axis: node_axis,
                        fraction: node_fraction,
                        first,
                        second,
                    };
                    (wrap_split(subtree, panel, axis, first_side, fraction), true)
                }
            }
            leaf @ Self::Leaf { .. } => (wrap_split(leaf, panel, axis, first_side, fraction), true),
        }
    }

    fn place(&self, dock: &mut DockState<Panel>, index: NodeIndex) {
        match self {
            Self::Leaf { tabs, active } => {
                if let egui_dock::Node::Leaf(leaf) = &mut dock.main_surface_mut()[index] {
                    leaf.active = egui_dock::TabIndex((*active).min(tabs.len().saturating_sub(1)));
                }
            }
            Self::Split {
                axis,
                fraction,
                first,
                second,
            } => {
                let tree = dock.main_surface_mut();
                let new = second.first_tabs().to_vec();
                let [a, b] = match axis {
                    crate::editor_layout::SplitAxis::Horizontal => tree.split_right(index, *fraction, new),
                    crate::editor_layout::SplitAxis::Vertical => tree.split_below(index, *fraction, new),
                };
                first.place(dock, a);
                second.place(dock, b);
            }
        }
    }
}

fn wrap_split(
    sibling: DockTree,
    panel: Panel,
    axis: crate::editor_layout::SplitAxis,
    first_side: bool,
    fraction: f32,
) -> DockTree {
    let fraction = if fraction.is_finite() {
        fraction.clamp(0.05, 0.95)
    } else {
        0.5
    };
    let leaf = DockTree::Leaf {
        tabs: vec![panel],
        active: 0,
    };
    if first_side {
        DockTree::Split {
            axis,
            fraction,
            first: Box::new(leaf),
            second: Box::new(sibling),
        }
    } else {
        DockTree::Split {
            axis,
            fraction,
            first: Box::new(sibling),
            second: Box::new(leaf),
        }
    }
}

fn replace_main_surface(dock: &mut DockState<Panel>, tree: &DockTree) {
    let mut fresh = DockState::new(tree.first_tabs().to_vec());
    tree.place(&mut fresh, NodeIndex::root());
    *dock.main_surface_mut() = std::mem::replace(fresh.main_surface_mut(), egui_dock::Tree::new(Vec::new()));
}

fn saved_closed_tab(panel: Panel, slot: &HiddenSlot) -> crate::editor_layout::SavedClosedTab {
    use crate::editor_layout::{SavedClosedTab, SavedCollapsed, tab_id};
    SavedClosedTab {
        panel: tab_id(&panel),
        tab_index: slot.tab_index,
        was_active: slot.was_active,
        before: slot.before.iter().map(tab_id).collect(),
        after: slot.after.iter().map(tab_id).collect(),
        collapsed: slot.collapsed.as_ref().map(|leaf| match leaf {
            CollapsedLeaf::Split {
                axis,
                first,
                fraction,
                sibling_tabs,
            } => SavedCollapsed::Split {
                axis: *axis,
                first: *first,
                fraction: *fraction,
                sibling_tabs: sibling_tabs.iter().map(tab_id).collect(),
            },
            CollapsedLeaf::Floating { rect } => SavedCollapsed::Floating { rect: *rect },
        }),
    }
}

fn panels_of_ids(ids: &[String]) -> Vec<Panel> {
    ids.iter()
        .filter_map(|id| crate::editor_layout::panel_of_tab(id))
        .collect()
}

fn hidden_slot_from_saved(saved: &crate::editor_layout::SavedClosedTab) -> HiddenSlot {
    use crate::editor_layout::SavedCollapsed;
    HiddenSlot {
        tab_index: saved.tab_index,
        was_active: saved.was_active,
        before: panels_of_ids(&saved.before),
        after: panels_of_ids(&saved.after),
        collapsed: saved.collapsed.as_ref().map(|leaf| match leaf {
            SavedCollapsed::Split {
                axis,
                first,
                fraction,
                sibling_tabs,
            } => CollapsedLeaf::Split {
                axis: *axis,
                first: *first,
                fraction: *fraction,
                sibling_tabs: panels_of_ids(sibling_tabs),
            },
            SavedCollapsed::Floating { rect } => CollapsedLeaf::Floating { rect: *rect },
        }),
    }
}

fn collect_subtree_tabs(tree: &egui_dock::Tree<Panel>, index: NodeIndex, out: &mut Vec<Panel>) {
    if index.0 >= tree.len() {
        return;
    }
    match &tree[index] {
        egui_dock::Node::Empty => {}
        egui_dock::Node::Leaf(leaf) => out.extend(leaf.tabs.iter().copied()),
        egui_dock::Node::Horizontal(_) | egui_dock::Node::Vertical(_) => {
            collect_subtree_tabs(tree, index.left(), out);
            collect_subtree_tabs(tree, index.right(), out);
        }
    }
}

/// Captures `panel`'s exact dock slot right before it is removed from `dock`.
#[must_use]
pub fn capture_hidden_slot(
    dock: &DockState<Panel>,
    rects: &crate::editor_layout::WindowRects,
    panel: Panel,
) -> Option<HiddenSlot> {
    let path = dock.find_tab(&panel)?;
    let leaf = dock.leaf(path.node_path()).ok()?;
    let tab_index = path.tab.0;
    let was_active = leaf.active == path.tab;
    let before = leaf.tabs[..tab_index].to_vec();
    let after = leaf.tabs[tab_index + 1..].to_vec();
    let collapsed = if leaf.tabs.len() == 1 {
        if path.surface.is_main() {
            path.node.parent().and_then(|parent| {
                let main = dock.main_surface();
                let (axis, fraction) = match &main[parent] {
                    egui_dock::Node::Horizontal(split) => {
                        (crate::editor_layout::SplitAxis::Horizontal, split.fraction)
                    }
                    egui_dock::Node::Vertical(split) => {
                        (crate::editor_layout::SplitAxis::Vertical, split.fraction)
                    }
                    _ => return None,
                };
                let first = path.node.is_left();
                let sibling_root = if first { parent.right() } else { parent.left() };
                let mut sibling_tabs = Vec::new();
                collect_subtree_tabs(main, sibling_root, &mut sibling_tabs);
                Some(CollapsedLeaf::Split {
                    axis,
                    first,
                    fraction,
                    sibling_tabs,
                })
            })
        } else {
            let rect = rects
                .get(&path.surface.0)
                .copied()
                .or_else(|| crate::editor_layout::restored_rect(panel))
                .filter(|r| r.2 > 0.0 && r.3 > 0.0);
            Some(CollapsedLeaf::Floating { rect })
        }
    } else {
        None
    };
    Some(HiddenSlot {
        tab_index,
        was_active,
        before,
        after,
        collapsed,
    })
}

/// Restores `panel` to its recorded `slot` in `dock`. Returns `true` when placed by slot, or
/// `false` when no anchor survived and the caller should fall back to the focused leaf.
pub fn restore_hidden_slot(
    dock: &mut DockState<Panel>,
    panel: Panel,
    slot: &HiddenSlot,
    activate: bool,
) -> bool {
    restore_hidden_slot_inner(dock, panel, slot, activate, true)
}

fn restore_hidden_slot_inner(
    dock: &mut DockState<Panel>,
    panel: Panel,
    slot: &HiddenSlot,
    activate: bool,
    remember_window: bool,
) -> bool {
    if let Some(path) = dock.find_tab(&panel) {
        if activate {
            let _ = dock.set_active_tab(path);
            dock.set_focused_node_and_surface(path.node_path());
        }
        return true;
    }
    // Step 1: if any former tab from the same leaf is present, insert at the exact relative index
    // (nearest surviving `after` tab first, else right after the nearest surviving `before` tab).
    let anchor = slot
        .after
        .iter()
        .chain(slot.before.iter().rev())
        .find_map(|peer| dock.find_tab(peer).map(|p| p.node_path()));
    if let Some(node_path) = anchor
        && let Ok(leaf) = dock.leaf_mut(node_path)
    {
        let pending_rect = (remember_window && !node_path.surface.is_main())
            .then(|| {
                leaf.tabs
                    .iter()
                    .find_map(|tab| crate::editor_layout::restored_rect(*tab))
            })
            .flatten();
        let insert_at = slot
            .after
            .iter()
            .find_map(|peer| leaf.tabs.iter().position(|t| t == peer))
            .or_else(|| {
                slot.before
                    .iter()
                    .rev()
                    .find_map(|peer| leaf.tabs.iter().position(|t| t == peer).map(|i| i + 1))
            })
            .unwrap_or_else(|| slot.tab_index.min(leaf.tabs.len()));
        leaf.tabs.insert(insert_at, panel);
        if let Some(rect) = pending_rect {
            // Re-inserting an earlier tab changes the window's first-tab identity used by OS
            // placement. Every peer must retain the rectangle of the reconstructed window.
            for tab in &leaf.tabs {
                crate::editor_layout::remember_restored_rect(*tab, rect);
            }
        }
        if activate || slot.was_active {
            leaf.active = egui_dock::TabIndex(insert_at);
        } else if leaf.active.0 >= insert_at {
            leaf.active = egui_dock::TabIndex(leaf.active.0 + 1);
        }
        if activate {
            dock.set_focused_node_and_surface(node_path);
        }
        return true;
    }
    // Step 2: if removing this tab collapsed a split or floating window, recreate it.
    match &slot.collapsed {
        Some(CollapsedLeaf::Split {
            axis,
            first,
            fraction,
            sibling_tabs,
        }) => {
            if let Some(tree) = DockTree::from_tree(dock.main_surface(), NodeIndex::root()) {
                let (next, placed) = tree.split_lca(sibling_tabs, panel, *axis, *first, *fraction);
                if placed {
                    replace_main_surface(dock, &next);
                    if activate && let Some(path) = dock.find_tab(&panel) {
                        let _ = dock.set_active_tab(path);
                        dock.set_focused_node_and_surface(path.node_path());
                    }
                    return true;
                }
            }
        }
        Some(CollapsedLeaf::Floating { rect }) => {
            let index = dock.add_window(vec![panel]);
            if let Some((x, y, w, h)) = *rect
                && let Some(state) = dock.get_window_state_mut(index)
            {
                let (pos, size) = crate::editor_layout::clamp_window([x, y], [w, h], [f32::MAX, f32::MAX]);
                if remember_window {
                    crate::editor_layout::remember_restored_rect(panel, (pos[0], pos[1], size[0], size[1]));
                }
                state
                    .set_position(egui::pos2(pos[0], pos[1]))
                    .set_size(egui::vec2(size[0], size[1]));
            }
            if activate && let Some(path) = dock.find_tab(&panel) {
                dock.set_focused_node_and_surface(path.node_path());
            }
            return true;
        }
        None => {}
    }
    false
}

/// Slots captured during `TabViewer::on_close` before the dock borrow ends.
#[derive(Resource, Default)]
struct ClosedTabSlots(Vec<(Panel, HiddenSlot)>);

/// Captures `tab`'s dock slot from the pre-frame snapshot when closed via its tab close button.
pub fn note_closed_tab(world: &mut World, tab: Panel, rects: &crate::editor_layout::WindowRects) {
    let slot = world.get_resource_mut::<AreaSnapshot>().and_then(|mut snap| {
        let slot = capture_hidden_slot(&snap.0, rects, tab)?;
        if let Some(path) = snap.0.find_tab(&tab) {
            snap.0.remove_tab(path);
        }
        Some(slot)
    });
    if let Some(slot) = slot {
        world
            .get_resource_or_insert_with(ClosedTabSlots::default)
            .0
            .push((tab, slot));
    }
}

fn tab_id_static(panel: Panel) -> &'static str {
    match panel {
        Panel::UtilityPanel(id, _) => {
            crate::utility_panel::intern(&format!("{}{id}", crate::editor_layout::UTILITY_TAB_PREFIX))
        }
        Panel::ToolView(id) => {
            crate::utility_panel::intern(&format!("{}{id}", crate::editor_layout::TOOL_VIEW_TAB_PREFIX))
        }
        Panel::ExtensionPanel(id, _) => {
            crate::utility_panel::intern(&format!("{}{id}", crate::editor_layout::EXTENSION_TAB_PREFIX))
        }
        other => other.id(),
    }
}

fn mode_park_key(workspace: &str, mode: EditorMode) -> String {
    format!("{workspace}@{}", mode.id())
}

fn floating_positions(doc: &LayoutDoc) -> BTreeMap<Vec<String>, [i32; 4]> {
    doc.floating
        .iter()
        .filter_map(|window| {
            let (x, y, w, h) = window.rect?;
            Some((
                window.tabs.clone(),
                [x, y, w, h].map(|value| value.round() as i32),
            ))
        })
        .collect()
}

/// Rectangles supplied by a layout restore before its floating windows have drawn.
pub(crate) fn restored_window_rects(dock: &DockState<Panel>) -> crate::editor_layout::WindowRects {
    dock.iter_surfaces_indexed()
        .filter_map(|(index, surface)| {
            let egui_dock::Surface::Window(tree, _) = surface else {
                return None;
            };
            let rect = tree
                .iter()
                .filter_map(|node| node.tabs())
                .flatten()
                .find_map(|panel| crate::editor_layout::restored_rect(*panel))?;
            Some((index.0, rect))
        })
        .collect()
}

/// The canonical published layout used by an explicit mode save, independent of profile hiding.
#[derive(Resource)]
pub(crate) struct CanonicalLayoutSnapshot {
    pub(crate) workspace: String,
    pub(crate) mode: EditorMode,
    pub(crate) doc: LayoutDoc,
}

fn populate_layout_instances(doc: &mut LayoutDoc, world: &World) {
    if let Some(states) = world.get_resource::<crate::panel_instances::PanelInstanceStates>() {
        let mut named = doc.panel_ids();
        named.extend(
            doc.floating
                .iter()
                .flat_map(|window| window.tabs.iter().map(String::as_str)),
        );
        doc.instances = states
            .states
            .iter()
            .filter(|(id, _)| named.contains(&id.as_str()))
            .map(|(id, state)| (id.clone(), state.clone()))
            .collect();
    }
}

/// The shell's workspace, maximize and drag-dwell state.
#[derive(Debug, Clone)]
pub struct DockViews {
    workspace: String,
    mode: EditorMode,
    parked: BTreeMap<String, DockState<Panel>>,
    maximized: Option<Maximized>,
    /// The feature profile generation last applied to the dock.
    profile_seen: u64,
    /// Tabs the feature profile closed, with their exact slot before hiding.
    stashed: Vec<(Panel, HiddenSlot)>,
    /// Tabs manually hidden or closed, with their exact slot before hiding (LIFO order).
    closed_slots: Vec<(Panel, HiddenSlot)>,
    /// Hidden slots parked per workspace.
    parked_closed: BTreeMap<String, Vec<(Panel, HiddenSlot)>>,
    /// Profile-hidden slots belonging to parked workspace docks.
    parked_stashed: BTreeMap<String, Vec<(Panel, HiddenSlot)>>,
    /// Floating rectangles parked with the dock that owns their surface indices.
    parked_rects: BTreeMap<String, crate::editor_layout::WindowRects>,
    /// The active dock's rectangles, retained across queued requests before another draw.
    active_rects: crate::editor_layout::WindowRects,
    /// [`crate::editor_layout::dock_fingerprint`] of the dock when the active workspace/mode was
    /// entered, with profile-hidden panels restored for comparison.
    baseline_fingerprint: Option<u64>,
    /// Drawn floating rectangles by saved tab identities, normalized to whole points.
    rectangle_baseline: Option<BTreeMap<Vec<String>, [i32; 4]>>,
    /// A drawn window moved or resized after initial placement.
    rectangles_edited: bool,
    /// Last observed rectangle hash, avoiding canonical layout allocation on unchanged frames.
    rectangles_seen: Option<u64>,
    /// Main-window size at the previous observation; resizing can clamp windows automatically.
    rectangle_screen: Option<[u32; 2]>,
    /// Whether startup workspace mode overrides have been applied from preferences.
    startup_synced: bool,
}

impl Default for DockViews {
    fn default() -> Self {
        Self {
            workspace: LEVEL_WORKSPACE.to_owned(),
            mode: EditorMode::World,
            parked: BTreeMap::new(),
            maximized: None,
            profile_seen: 0,
            stashed: Vec::new(),
            closed_slots: Vec::new(),
            parked_closed: BTreeMap::new(),
            parked_stashed: BTreeMap::new(),
            parked_rects: BTreeMap::new(),
            active_rects: crate::editor_layout::WindowRects::new(),
            baseline_fingerprint: None,
            rectangle_baseline: None,
            rectangles_edited: false,
            rectangles_seen: None,
            rectangle_screen: None,
            startup_synced: false,
        }
    }
}

impl DockViews {
    /// The current workspace id.
    #[must_use]
    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    /// Whether the full-screen viewport shows (the shell then skips its menus, toolbars and status
    /// bar).
    #[must_use]
    pub fn chrome_hidden(&self) -> bool {
        self.maximized.as_ref().is_some_and(|m| m.fullscreen)
    }

    /// The maximized panel, if any.
    #[must_use]
    pub fn maximized(&self) -> Option<Panel> {
        self.maximized.as_ref().map(|m| m.panel)
    }

    /// The dock to save and report: the one a maximized tab replaced, else `dock`.
    #[must_use]
    pub fn base_dock<'a>(&'a self, dock: &'a DockState<Panel>) -> &'a DockState<Panel> {
        self.maximized.as_ref().map_or(dock, |m| &m.saved)
    }

    /// The dock a maximized tab replaced, else `dock`, to edit: background tab changes (an
    /// extension's panel coming or going) land there, so the one-tab dock stays one tab and a
    /// restore keeps them.
    pub fn base_dock_mut<'a>(&'a mut self, dock: &'a mut DockState<Panel>) -> &'a mut DockState<Panel> {
        match self.maximized.as_mut() {
            Some(m) => &mut m.saved,
            None => dock,
        }
    }

    /// Drops the maximize state without restoring (the shell replaced the whole layout).
    pub fn forget_maximize(&mut self) {
        self.maximized = None;
    }

    /// Puts the dock a maximized tab replaced back. Returns whether one was.
    pub fn restore(&mut self, dock: &mut DockState<Panel>) -> bool {
        match self.maximized.take() {
            Some(m) => {
                *dock = m.saved;
                true
            }
            None => false,
        }
    }

    /// The current editor mode.
    #[must_use]
    pub fn mode(&self) -> EditorMode {
        self.mode
    }

    pub(crate) fn profile_revision(&self) -> u64 {
        self.profile_seen
    }

    /// Notes the current dock as the unedited baseline for the active workspace/mode, with
    /// profile-hidden panels restored for comparison. Later queued edits keep this reference.
    pub fn note_baseline(&mut self, dock: &DockState<Panel>) {
        self.baseline_fingerprint = Some(self.fingerprint(dock));
        self.rectangle_baseline = None;
        self.rectangles_edited = false;
        self.rectangles_seen = None;
        self.rectangle_screen = None;
        self.profile_seen = 0;
    }

    /// Initializes a missing baseline without replacing one captured before queued user edits.
    /// Profile-hidden panels and unsaved tabs do not affect that canonical reference.
    pub fn settle_baseline(&mut self, dock: &DockState<Panel>) {
        if self.baseline_fingerprint.is_none() {
            self.note_baseline(dock);
        }
    }

    /// What a saved layout keeps of the dock (a maximized tab shows alone; the dock it replaced
    /// is the one to measure).
    fn fingerprint(&self, dock: &DockState<Panel>) -> u64 {
        crate::editor_layout::dock_fingerprint(&self.persistence_dock(dock))
    }

    /// The persistent dock includes temporarily hidden panels without changing the live dock or
    /// scheduling floating window placement in egui.
    fn persistence_dock<'a>(&'a self, dock: &'a DockState<Panel>) -> std::borrow::Cow<'a, DockState<Panel>> {
        let base = self.base_dock(dock);
        if self.stashed.is_empty() {
            return std::borrow::Cow::Borrowed(base);
        }
        let mut next = base.clone();
        for (panel, slot) in self.stashed.iter().rev() {
            if next.find_tab(panel).is_none()
                && !restore_hidden_slot_inner(&mut next, *panel, slot, false, false)
            {
                let _ = add_tab(&mut next, *panel, None);
            }
        }
        std::borrow::Cow::Owned(next)
    }

    pub(crate) fn base_rects<'a>(
        &'a self,
        rects: &'a crate::editor_layout::WindowRects,
    ) -> &'a crate::editor_layout::WindowRects {
        self.maximized.as_ref().map_or(rects, |m| &m.rects)
    }

    fn persistence_layout(
        &self,
        dock: &DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
    ) -> LayoutDoc {
        let _span = tracing::debug_span!("editor.workspace_persistent_layout").entered();
        let next = self.persistence_dock(dock);
        let mut positions = self.base_rects(rects).clone();
        for (panel, slot) in &self.stashed {
            if let Some(CollapsedLeaf::Floating { rect: Some(rect) }) = &slot.collapsed
                && let Some(path) = next.find_tab(panel)
                && !path.surface.is_main()
            {
                positions.entry(path.surface.0).or_insert(*rect);
            }
        }
        LayoutDoc::from_dock_with(&next, &positions)
    }

    /// Closed-tab slots in save order, capped at [`crate::editor_layout::MAX_TABS`].
    pub(crate) fn saved_closed_tabs(&self) -> Vec<crate::editor_layout::SavedClosedTab> {
        self.closed_slots
            .iter()
            .take(crate::editor_layout::MAX_TABS)
            .map(|(panel, slot)| saved_closed_tab(*panel, slot))
            .collect()
    }

    /// Replaces this workspace's closed-tab slots with those read from a layout file.
    pub(crate) fn import_closed_slots(&mut self, tabs: &[crate::editor_layout::SavedClosedTab]) {
        self.closed_slots.clear();
        for saved in tabs.iter().take(crate::editor_layout::MAX_TABS) {
            let Some(panel) = crate::editor_layout::panel_of_tab(&saved.panel) else {
                continue;
            };
            self.closed_slots.push((panel, hidden_slot_from_saved(saved)));
        }
    }

    pub(crate) fn persistent_snapshot(
        &self,
        dock: &DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        world: &World,
    ) -> LayoutDoc {
        let mut doc = self.persistence_layout(dock, rects);
        populate_layout_instances(&mut doc, world);
        crate::editor_layout::fill_saved_view_state(&mut doc, world, self.saved_closed_tabs());
        doc
    }

    pub(crate) fn note_applied_geometry(&mut self, before: &LayoutDoc, after: &LayoutDoc) {
        self.rectangles_edited |= floating_positions(before) != floating_positions(after);
    }

    /// Records only geometry changes after a window has drawn. First placement, screen-size
    /// changes and automatic clamping establish positions without dirtying the layout.
    pub(crate) fn observe_window_rects(
        &mut self,
        dock: &DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        screen: [f32; 2],
        automatic: bool,
    ) {
        if self.maximized.is_some() {
            return;
        }
        let seen = crate::editor_layout::rects_fingerprint(rects);
        let screen = screen.map(f32::to_bits);
        let resized = self.rectangle_screen.is_some_and(|old| old != screen);
        if self.rectangles_seen == Some(seen) && !resized && !automatic {
            return;
        }
        self.rectangles_seen = Some(seen);
        self.rectangle_screen = Some(screen);
        self.active_rects = rects.clone();
        let positions = floating_positions(&self.persistence_layout(dock, rects));
        let baseline = self.rectangle_baseline.get_or_insert_with(BTreeMap::new);
        for (tabs, rect) in positions {
            match baseline.entry(tabs) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(rect);
                }
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    if automatic || resized {
                        entry.insert(rect);
                    } else if *entry.get() != rect {
                        self.rectangles_edited = true;
                    }
                }
            }
        }
    }

    /// Clears remembered hidden/closed tab slots and schedules the active profile for a replacement
    /// layout. Slots from the previous layout must not restore panels into its replacement.
    pub fn clear_hidden_slots(&mut self) {
        self.closed_slots.clear();
        self.stashed.clear();
        self.profile_seen = 0;
    }

    /// Records a hidden/closed panel's dock slot so opening it again restores it there.
    pub fn record_hidden_slot(&mut self, panel: Panel, slot: HiddenSlot) {
        self.closed_slots.retain(|(p, _)| *p != panel);
        self.closed_slots.push((panel, slot));
    }

    /// Moves any tab slots captured by `TabViewer::on_close` into this workspace's hidden slots.
    pub fn drain_closed_tabs(&mut self, world: &mut World) {
        if let Some(closed) = world.remove_resource::<ClosedTabSlots>() {
            for (panel, slot) in closed.0 {
                self.record_hidden_slot(panel, slot);
            }
        }
    }

    pub(crate) fn drain_closed_tabs_with_dock(
        &mut self,
        dock: &mut DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        world: &mut World,
    ) -> bool {
        let mut restored = false;
        if let Some(closed) = world.remove_resource::<ClosedTabSlots>() {
            for (panel, slot) in closed.0 {
                if self.maximized.as_ref().is_some_and(|m| m.panel == panel) {
                    let positions = self.base_rects(rects).clone();
                    self.hide_panel(dock, &positions, panel);
                    restored = true;
                } else {
                    self.record_hidden_slot(panel, slot);
                }
            }
        }
        restored
    }

    /// Hides (closes) `panel` in `dock`, remembering its exact dock slot so opening it again puts
    /// it back in its old slot. Returns whether the panel was open.
    pub fn hide_panel(
        &mut self,
        dock: &mut DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        panel: Panel,
    ) -> bool {
        let rects = self.base_rects(rects).clone();
        self.restore(dock);
        let Some(slot) = capture_hidden_slot(dock, &rects, panel) else {
            return false;
        };
        let Some(path) = dock.find_tab(&panel) else {
            return false;
        };
        dock.remove_tab(path);
        self.record_hidden_slot(panel, slot);
        true
    }

    /// Attempts to restore `panel` from its remembered hidden slot into `dock`. Returns `true` if
    /// a remembered slot placed it.
    pub fn restore_hidden_slot(&mut self, dock: &mut DockState<Panel>, panel: Panel, activate: bool) -> bool {
        let Some(pos) = self.closed_slots.iter().rposition(|(p, _)| *p == panel) else {
            return false;
        };
        let (_, slot) = self.closed_slots.remove(pos);
        restore_hidden_slot(dock, panel, &slot, activate)
    }

    /// Applies any persisted workspace mode override for the startup workspace once per session,
    /// and initializes the layout baseline fingerprint.
    pub fn sync_startup_mode(&mut self, dock: &mut DockState<Panel>, world: &mut World) {
        sync_workspace_modes(world);
        if self.startup_synced {
            return;
        }
        self.startup_synced = true;
        let mode = workspace_mode(world, &self.workspace);
        if mode != self.mode {
            self.mode = mode;
            activate_mode(world, mode);
        }
        if self.baseline_fingerprint.is_none() {
            self.note_baseline(dock);
        }
    }

    /// Persists the active workspace's layout override when its dock was edited: called on a
    /// workspace or mode switch, and on editor exit. Writes only for a workspace that owns an
    /// override file (`workspace_layout_override_path`), and only when the dock's saved layout
    /// differs from the baseline; the floating windows keep the rectangles in `rects`.
    pub fn save_mode_layout_on_exit(
        &self,
        dock: &DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        world: &World,
    ) {
        self.persist_active_override(dock, rects, world);
    }

    /// The layout override file of the active workspace/mode in `world`, when it owns one.
    fn override_file(&self, world: &World) -> Option<PathBuf> {
        config_dir_of(world)
            .and_then(|config| workspace_layout_override_path(&config, &self.workspace, self.mode))
    }

    /// Deletes the layout override file of the active workspace/mode, when it has one (Reset to
    /// built-in).
    pub fn clear_active_mode_layout(&self, world: &World) {
        let Some(path) = self.override_file(world) else {
            return;
        };
        if let Err(err) = remove_file(&path) {
            tracing::warn!(target: "regia_editor", "layout override not deleted: {err}");
        }
    }

    fn persist_active_override(
        &self,
        dock: &DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        world: &World,
    ) {
        let Some(baseline) = self.baseline_fingerprint else {
            return;
        };
        let edited = baseline != self.fingerprint(dock) || self.rectangles_edited;
        if !edited && self.rectangle_baseline.is_some() {
            return;
        }
        let Some(path) = self.override_file(world) else {
            return;
        };
        let mut doc = self.persistence_layout(dock, rects);
        if !edited {
            // Hosts that drive DockViews directly supply final rectangles without shell frames.
            let previous = read_layout_override(&path).map(|doc| floating_positions(&doc));
            let current = floating_positions(&doc);
            if !previous.is_some_and(|old| {
                current
                    .iter()
                    .any(|(tabs, rect)| old.get(tabs).is_some_and(|before| before != rect))
            }) {
                return;
            }
        }
        populate_layout_instances(&mut doc, world);
        crate::editor_layout::fill_saved_view_state(&mut doc, world, self.saved_closed_tabs());
        // The folder may not exist yet (the first override of this user config).
        let written = path
            .parent()
            .map_or(Ok(()), |dir| {
                std::fs::create_dir_all(dir).map_err(|e| {
                    WorkspaceError::new("layout_io", format!("cannot create {}: {e}", dir.display()))
                })
            })
            .and_then(|()| {
                crate::editor_layout::write_layout_file(&path, &doc).map_err(WorkspaceError::from)
            });
        if let Err(err) = written {
            tracing::warn!(target: "regia_editor", "layout override not saved: {err}");
        }
    }

    /// The status to publish.
    #[must_use]
    pub fn status(&self) -> ViewStatus {
        ViewStatus {
            workspace: self.workspace.clone(),
            mode: self.mode,
            maximized: self.maximized.as_ref().map(|m| tab_id_static(m.panel)),
            fullscreen: self.chrome_hidden(),
            parked: self.parked.keys().cloned().collect(),
        }
    }

    /// Publishes [`ViewStatus`] when it changed.
    pub fn publish(&self, world: &mut World) {
        // Compared field by field first, so an unchanged state allocates nothing per frame.
        let maximized = self.maximized.as_ref().map(|m| tab_id_static(m.panel));
        let same = world.get_resource::<ViewStatus>().is_some_and(|s| {
            s.workspace == self.workspace
                && s.mode == self.mode
                && s.maximized == maximized
                && s.fullscreen == self.chrome_hidden()
                && s.parked.len() == self.parked.len()
                && s.parked.iter().zip(self.parked.keys()).all(|(a, b)| a == b)
        });
        if !same {
            world.insert_resource(self.status());
        }
    }

    /// Performs the queued [`ViewRequest`]s on `dock`, without floating window rectangles (a
    /// switch then saves a workspace's override with none; the shell passes its rectangles
    /// through [`Self::apply_requests_with_rects`]). Returns a status line for the last request
    /// that produced one.
    pub fn apply_requests(&mut self, dock: &mut DockState<Panel>, world: &mut World) -> Option<String> {
        let rects = crate::editor_layout::WindowRects::new();
        self.apply_requests_with_rects(dock, &rects, world)
    }

    /// Performs the queued [`ViewRequest`]s on `dock`; `rects` are the floating windows' last
    /// drawn rectangles, saved with the dock a switch parks under an override file. Returns a
    /// status line for the last request that produced one.
    pub fn apply_requests_with_rects(
        &mut self,
        dock: &mut DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        world: &mut World,
    ) -> Option<String> {
        let requests = world.remove_resource::<ViewRequests>()?;
        let mut toast = None;
        let mut positions = self.base_rects(rects).clone();
        for request in requests.pending {
            let previous_workspace = self.workspace.clone();
            let previous_mode = self.mode;
            match self.apply_with_rects(dock, &positions, world, request) {
                Ok(Some(line)) => toast = Some(line),
                Ok(None) => {}
                Err(err) => toast = Some(err.message),
            }
            if previous_workspace != self.workspace || previous_mode != self.mode {
                positions = self.active_rects.clone();
            }
        }
        toast
    }

    /// Performs one request, without floating window rectangles
    /// (see [`Self::apply_requests_with_rects`]).
    ///
    /// # Errors
    ///
    /// The request's [`WorkspaceError`].
    pub fn apply(
        &mut self,
        dock: &mut DockState<Panel>,
        world: &mut World,
        request: ViewRequest,
    ) -> Result<Option<String>, WorkspaceError> {
        let rects = crate::editor_layout::WindowRects::new();
        self.apply_with_rects(dock, &rects, world, request)
    }

    /// Performs one request; `rects` are the floating windows' last drawn rectangles.
    ///
    /// # Errors
    ///
    /// The request's [`WorkspaceError`].
    pub fn apply_with_rects(
        &mut self,
        dock: &mut DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        world: &mut World,
        request: ViewRequest,
    ) -> Result<Option<String>, WorkspaceError> {
        let positions = self.base_rects(rects).clone();
        let rects = &positions;
        self.active_rects = positions.clone();
        match request {
            ViewRequest::SetWorkspace(id) => self.set_workspace(dock, rects, world, &id).map(Some),
            ViewRequest::SetWorkspaceMode { id, mode } => {
                let same_ws = id == self.workspace;
                let prev_mode = self.mode;
                let result = if same_ws {
                    self.set_workspace(dock, rects, world, &id)?
                } else {
                    // Persist the workspace's new mode first so `set_workspace` loads the saved
                    // per-mode layout override for `mode`, when the workspace owns one.
                    persist_workspace_mode_override(world, &id, mode);
                    self.set_workspace(dock, rects, world, &id)?
                };
                if same_ws {
                    if mode != prev_mode {
                        // The dock edited in the previous mode goes to its own override file first.
                        self.persist_active_override(dock, rects, world);
                        let old_key = mode_park_key(&self.workspace, prev_mode);
                        let new_key = mode_park_key(&self.workspace, mode);
                        self.parked_rects.insert(old_key.clone(), rects.clone());
                        self.parked_stashed.insert(old_key.clone(), self.stashed.clone());
                        let restored = self.parked.remove(&new_key).or_else(|| {
                            (mode_layout_workspace(mode) == Some(self.workspace.as_str())
                                || (mode == EditorMode::Modeling
                                    && built_in_workspace(&self.workspace).is_some()))
                            .then(|| config_dir_of(world).and_then(|cfg| read_mode_layout(&cfg, mode)))
                            .flatten()
                            .and_then(|doc| {
                                let (mut next, report) = doc.to_dock().ok()?;
                                let _ = crate::utility_panel::resolve_restored_tabs(
                                    world,
                                    &mut next,
                                    &report.utility,
                                );
                                Some(next)
                            })
                        });
                        if let Some(next) = restored {
                            self.restore(dock);
                            let left = std::mem::replace(dock, next);
                            self.parked.insert(old_key, left);
                            self.stashed = self.parked_stashed.remove(&new_key).unwrap_or_default();
                            self.active_rects = self
                                .parked_rects
                                .remove(&new_key)
                                .unwrap_or_else(|| restored_window_rects(dock));
                            self.profile_seen = 0;
                        } else {
                            self.parked.insert(old_key, self.base_dock(dock).clone());
                        }
                    }
                    persist_workspace_mode_override(world, &id, mode);
                }
                self.mode = mode;
                activate_mode(world, mode);
                if let Some(panel) = mode.panels().first().copied() {
                    if let Some(path) = dock.find_tab(&panel) {
                        let _ = dock.set_active_tab(path);
                    } else {
                        add_tab(dock, panel, None)?;
                    }
                }
                if mode != prev_mode {
                    // The mode's automatically opened palette belongs to its initial layout.
                    self.note_baseline(dock);
                }
                Ok(Some(result))
            }
            ViewRequest::Join { from, into } => {
                let mut next = self.base_dock(dock).clone();
                join_areas(&mut next, from, into)?;
                self.forget_maximize();
                *dock = next;
                Ok(Some(tr!("ed-workspaces-areas-joined", "Areas joined")))
            }
            ViewRequest::Swap { from, other } => {
                let mut next = self.base_dock(dock).clone();
                swap_areas(&mut next, from, other)?;
                self.forget_maximize();
                *dock = next;
                Ok(Some(tr!("ed-workspaces-areas-swapped", "Areas swapped")))
            }
            ViewRequest::Move { panel, to } => {
                let mut next = self.base_dock(dock).clone();
                crate::dock_targets::move_panel(&mut next, panel, to)?;
                self.forget_maximize();
                *dock = next;
                Ok(Some(tr!(
                    "ed-workspaces-panel-moved",
                    "{ $panel } moved",
                    panel = panel.display_title()
                )))
            }
            ViewRequest::ToggleMaximize(panel) => {
                if self.restore(dock) {
                    return Ok(Some(tr!("ed-workspaces-panel-restored", "Panel restored")));
                }
                // The named tab (the key path names the hovered group's), else the focused one,
                // else the viewport, else any. A menu click or the palette leaves the pointer over
                // some dock group, so only the key path may use the hover.
                let panel = panel
                    .or_else(|| focused_tab(dock))
                    .or_else(|| dock.find_tab(&Panel::Viewport).map(|_| Panel::Viewport))
                    .or_else(|| dock.iter_all_tabs().next().map(|(_, tab)| *tab))
                    .ok_or_else(|| WorkspaceError::new("panel_not_open", "no tab to maximize"))?;
                self.maximize(dock, rects, panel, false)?;
                Ok(Some(tr!(
                    "ed-workspaces-panel-maximized",
                    "{ $panel } maximized (Ctrl+Space restores)",
                    panel = panel.display_title()
                )))
            }
            ViewRequest::ToggleFullscreen => {
                let was_fullscreen = self.chrome_hidden();
                self.restore(dock);
                if was_fullscreen {
                    return Ok(Some(tr!(
                        "ed-workspaces-left-fullscreen",
                        "Left the full-screen viewport"
                    )));
                }
                self.maximize(dock, rects, Panel::Viewport, true)?;
                Ok(Some(tr!(
                    "ed-workspaces-fullscreen-entered",
                    "Full-screen viewport (F11 or Escape leaves)"
                )))
            }
            ViewRequest::LeaveFullscreen => {
                if self.chrome_hidden() {
                    self.restore(dock);
                    return Ok(Some(tr!(
                        "ed-workspaces-left-fullscreen",
                        "Left the full-screen viewport"
                    )));
                }
                Ok(None)
            }
            ViewRequest::AddTab { panel, near } => {
                self.restore(dock);
                add_tab(dock, panel, near)?;
                Ok(Some(tr!(
                    "ed-workspaces-tab-added",
                    "{ $panel } tab added",
                    panel = panel.display_title()
                )))
            }
            ViewRequest::Replace { from, to } => {
                self.restore(dock);
                replace_tab(dock, from, to)?;
                Ok(Some(tr!(
                    "ed-workspaces-panel-replaced",
                    "{ $from } replaced by { $to }",
                    from = from.display_title(),
                    to = to.display_title()
                )))
            }
            ViewRequest::Focus(panel) => {
                let path = dock.find_tab(&panel).ok_or_else(|| panel_not_open(panel))?;
                let _ = dock.set_active_tab(path);
                dock.set_focused_node_and_surface(path.node_path());
                // A tab picked from the overflow list scrolls into its bar (ADR-7902).
                if let Some(strips) = world.get_resource::<TabStrips>()
                    && let Some(tab_rect) = strips.rect(panel)
                    && let Ok(leaf) = dock.leaf_mut(path.node_path())
                {
                    let bar = tab_bar_rect(leaf.rect, strips.bar_height);
                    leaf.scroll = scroll_to_reveal(leaf.scroll, tab_rect, visible_tab_strip(bar));
                }
                Ok(None)
            }
        }
    }

    /// Shows `panel` alone in the dock area, keeping the current dock to restore.
    fn maximize(
        &mut self,
        dock: &mut DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        panel: Panel,
        fullscreen: bool,
    ) -> Result<(), WorkspaceError> {
        // Full screen shows the viewport even when its tab was closed.
        if !fullscreen && dock.find_tab(&panel).is_none() {
            return Err(panel_not_open(panel));
        }
        let saved = std::mem::replace(dock, DockState::new(vec![panel]));
        self.maximized = Some(Maximized {
            saved,
            rects: rects.clone(),
            panel,
            fullscreen,
        });
        Ok(())
    }

    /// Parks the shown dock under the current workspace and shows workspace `id`. `rects` are the
    /// floating windows' last drawn rectangles, saved with the dock when it owns an override file.
    fn set_workspace(
        &mut self,
        dock: &mut DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        world: &mut World,
        id: &str,
    ) -> Result<String, WorkspaceError> {
        sync_workspace_modes(world);
        let mode = workspace_mode(world, id);
        let fresh = !self.parked.contains_key(id) && id != self.workspace;
        let load_doc = |world: &mut World, doc: &LayoutDoc| -> Result<DockState<Panel>, WorkspaceError> {
            let (mut next, report) = doc.to_dock()?;
            let _ = crate::utility_panel::resolve_restored_tabs(world, &mut next, &report.utility);
            Ok(next)
        };
        let (next, title, profiler, from_override) = if let Some(extension_id) = id.strip_prefix("extension:")
        {
            // Validate the live registration before considering a parked copy.
            let desc = crate::extension::context::live_workspaces(world)
                .find(|(_, desc)| desc.id == extension_id)
                .map(|(_, desc)| desc.clone())
                .ok_or_else(|| unknown_workspace(id))?;
            let next = match self.parked.remove(id) {
                Some(parked) => parked,
                None => load_doc(world, &desc.layout)?,
            };
            (next, desc.title, false, false)
        } else if let Some(name) = id.strip_prefix(USER_WORKSPACE_PREFIX) {
            let parked = self.parked.remove(id);
            let next = match parked {
                Some(dock) => dock,
                None => {
                    let dir = layout_dir_of(world).ok_or_else(|| {
                        WorkspaceError::new("no_user_config", "this editor keeps no per-user files")
                    })?;
                    let (layout, doc) = read_named_layout(&dir, name).map_err(|_| unknown_workspace(id))?;
                    if !layout.workspace {
                        return Err(unknown_workspace(id));
                    }
                    load_doc(world, &doc)?
                }
            };
            (next, name.to_owned(), false, false)
        } else {
            let built_in = built_in_workspace(id).ok_or_else(|| unknown_workspace(id))?;
            let (next, from_override) = match self.parked.remove(id) {
                Some(parked) => (parked, false),
                None => {
                    // The workspace's own override file: its mode's file when it declares the
                    // mode, else its `ws_<workspace>` file in World mode.
                    let saved = config_dir_of(world).and_then(|cfg| {
                        workspace_layout_override_path(&cfg, id, mode)
                            .and_then(|path| read_layout_override(&path))
                            // Older versions wrote Modeling overrides without a declaring
                            // workspace. Keep those built-in readers without allowing writes.
                            .or_else(|| {
                                (mode == EditorMode::Modeling)
                                    .then(|| read_mode_layout(&cfg, mode))
                                    .flatten()
                            })
                    });
                    match saved.and_then(|doc| load_doc(world, &doc).ok()) {
                        Some(restored) => (restored, true),
                        None => (built_in.dock(), false),
                    }
                }
            };
            (
                next,
                built_in.title_text(),
                built_in.opens_profiler,
                from_override,
            )
        };
        if id != self.workspace {
            self.persist_active_override(dock, rects, world);
        }
        self.restore(dock);
        self.mode = mode;
        activate_mode(world, mode);
        if id == self.workspace {
            // Re-selecting the current workspace keeps its dock.
            self.parked.remove(id);
            return Ok(workspace_status(&title));
        }
        let prev_workspace = std::mem::replace(&mut self.workspace, id.to_owned());
        let left = std::mem::replace(dock, next);
        self.parked_rects.insert(prev_workspace.clone(), rects.clone());
        self.active_rects = self
            .parked_rects
            .remove(id)
            .unwrap_or_else(|| restored_window_rects(dock));
        self.parked.insert(prev_workspace.clone(), left);
        let prev_closed = std::mem::take(&mut self.closed_slots);
        if !prev_closed.is_empty() {
            self.parked_closed.insert(prev_workspace.clone(), prev_closed);
        }
        self.parked_stashed
            .insert(prev_workspace, std::mem::take(&mut self.stashed));
        self.stashed = self.parked_stashed.remove(id).unwrap_or_default();
        if let Some(restored_closed) = self.parked_closed.remove(id) {
            self.closed_slots = restored_closed;
        }
        if fresh
            && !from_override
            && let Some(panel) = mode.panels().first().copied()
        {
            if let Some(path) = dock.find_tab(&panel) {
                let _ = dock.set_active_tab(path);
            } else {
                add_tab(dock, panel, None)?;
            }
        }
        self.note_baseline(dock);
        // The feature profile applies to the new dock on the next sync.
        self.profile_seen = 0;
        if profiler {
            world
                .get_resource_or_insert_with(crate::profiler_panel::ProfilerPanel::default)
                .open = true;
        }
        Ok(workspace_status(&title))
    }

    /// Applies the open project's feature profile to the dock when it changed: hidden panels'
    /// tabs close (remembering their exact dock slot), and tabs it closed before come back to
    /// their exact old slot when shown again (ADR-14111).
    pub fn sync_profile(&mut self, dock: &mut DockState<Panel>, world: &mut World) {
        self.sync_profile_with_rects(dock, &crate::editor_layout::WindowRects::new(), world);
    }

    /// Like [`Self::sync_profile`], also recording floating window rectangles from `rects`.
    pub fn sync_profile_with_rects(
        &mut self,
        dock: &mut DockState<Panel>,
        rects: &crate::editor_layout::WindowRects,
        world: &mut World,
    ) {
        crate::feature_profiles::sync(world);
        let Some(active) = world.get_resource::<crate::feature_profiles::ActiveFeatureProfile>() else {
            return;
        };
        if active.generation == self.profile_seen {
            return;
        }
        self.profile_seen = active.generation;
        let profile = active.profile.clone();
        let rects = self.base_rects(rects).clone();
        self.restore(dock);
        // Restore in reverse hide order so collapsed splits or floating windows recreate before
        // sibling tabs re-insert into them.
        let mut still_hidden = Vec::new();
        for (panel, slot) in std::mem::take(&mut self.stashed).into_iter().rev() {
            if profile.hides_panel(panel) {
                still_hidden.push((panel, slot));
            } else if dock.find_tab(&panel).is_none() && !restore_hidden_slot(dock, panel, &slot, false) {
                let _ = add_tab(dock, panel, None);
            }
        }
        still_hidden.reverse();
        self.stashed = still_hidden;
        let hidden: Vec<Panel> = dock
            .iter_all_tabs()
            .map(|(_, tab)| *tab)
            .filter(|tab| profile.hides_panel(*tab))
            .collect();
        for panel in hidden {
            let Some(slot) = capture_hidden_slot(dock, &rects, panel) else {
                continue;
            };
            let Some(path) = dock.find_tab(&panel) else {
                continue;
            };
            dock.remove_tab(path);
            self.stashed.push((panel, slot));
        }
        // Persistent comparisons restore these slots, so applying a profile does not replace
        // the reference against which manual edits are measured.
    }
}

/// The tab an item is being dragged over and since when (`(tab, first frame, last frame)` in
/// egui's `cumulative_frame_nr`).
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TabDwell(pub Option<(Panel, u64, u64)>);

impl TabDwell {
    /// Notes that an item is dragged over `tab` in egui frame `frame`. Returns `true` once, on the
    /// frame the dwell reaches [`DWELL_FRAMES`] (the caller brings the tab forward). Two passes of
    /// one frame count once; a frame without a hover restarts it.
    pub fn note(&mut self, tab: Panel, frame: u64) -> bool {
        match &mut self.0 {
            Some((panel, since, last)) if *panel == tab && (*last == frame || *last + 1 == frame) => {
                let before = *last - *since;
                *last = frame;
                let now = frame - *since;
                before < DWELL_FRAMES && now >= DWELL_FRAMES
            }
            _ => {
                self.0 = Some((tab, frame, frame));
                false
            }
        }
    }
}

/// A tab button's hook: while an item (asset, entity) is dragged and the pointer is on `tab`'s
/// button, count frames; after [`DWELL_FRAMES`] the tab comes forward.
pub fn tab_drag_dwell(world: &mut World, tab: Panel, response: &egui::Response) {
    if !egui::DragAndDrop::has_any_payload(&response.ctx) || !response.contains_pointer() {
        return;
    }
    let frame = response.ctx.cumulative_frame_nr();
    // Keep frames coming while the pointer rests on the tab.
    response.ctx.request_repaint();
    if world
        .get_resource_or_insert_with(TabDwell::default)
        .note(tab, frame)
    {
        ViewRequests::push(world, ViewRequest::Focus(tab));
    }
}

fn unknown_workspace(id: &str) -> WorkspaceError {
    WorkspaceError::new(
        "unknown_workspace",
        format!("no workspace has the id {id:?} (editor.workspace_list lists them)"),
    )
}

pub(crate) fn panel_not_open(panel: Panel) -> WorkspaceError {
    WorkspaceError::new(
        "panel_not_open",
        format!("the {} panel has no tab", crate::editor_layout::tab_id(&panel)),
    )
}

fn bad_area() -> WorkspaceError {
    WorkspaceError::new(
        "bad_pane_request",
        "choose two different areas; joined areas must share an edge on the same surface",
    )
}

// Original normalized split-tree geometry, derived from the public egui_dock API (ADR-8197).
// Painted rectangles are unavailable before a frame and include separators; topology is stable.
pub(crate) fn area_rect(dock: &DockState<Panel>, path: egui_dock::NodePath) -> Option<[f64; 4]> {
    let mut route = Vec::new();
    let mut child = path.node;
    while let Some(parent) = child.parent() {
        route.push((parent, child.is_left()));
        child = parent;
    }
    let mut rect = [0.0, 0.0, 1.0, 1.0];
    for (parent, first) in route.into_iter().rev() {
        let node = dock.node(egui_dock::NodePath::new(path.surface, parent)).ok()?;
        let (axis, fraction) = match node {
            egui_dock::Node::Horizontal(split) => (0, f64::from(split.fraction)),
            egui_dock::Node::Vertical(split) => (1, f64::from(split.fraction)),
            _ => return None,
        };
        if !fraction.is_finite() || !(0.0..=1.0).contains(&fraction) {
            return None;
        }
        let cut = rect[axis] + (rect[axis + 2] - rect[axis]) * fraction;
        rect[if first { axis + 2 } else { axis }] = cut;
    }
    Some(rect)
}

fn neighboring(dock: &DockState<Panel>, a: egui_dock::NodePath, b: egui_dock::NodePath) -> bool {
    if a == b || a.surface != b.surface {
        return false;
    }
    let (Some(a), Some(b)) = (area_rect(dock, a), area_rect(dock, b)) else {
        return false;
    };
    if a[0] >= a[2] || a[1] >= a[3] || b[0] >= b[2] || b[1] >= b[3] {
        return false;
    }
    ((a[2] == b[0] || b[2] == a[0]) && a[1].max(b[1]) < a[3].min(b[3]))
        || ((a[3] == b[1] || b[3] == a[1]) && a[0].max(b[0]) < a[2].min(b[2]))
}

/// Joins two neighboring areas atomically, appending source tabs and preserving the target's
/// active tab. The emptied source leaf collapses through the dock's public API.
///
/// # Errors
///
/// `panel_not_open` or `bad_pane_request`; a refused operation leaves `dock` unchanged.
pub fn join_areas(dock: &mut DockState<Panel>, from: Panel, into: Panel) -> Result<(), WorkspaceError> {
    let _span = tracing::debug_span!("editor.layout_join").entered();
    let source = dock
        .find_tab(&from)
        .ok_or_else(|| panel_not_open(from))?
        .node_path();
    let target = dock
        .find_tab(&into)
        .ok_or_else(|| panel_not_open(into))?
        .node_path();
    if !neighboring(dock, source, target) {
        return Err(bad_area());
    }
    let tabs = dock.leaf(source).map_err(|_| bad_area())?.tabs.clone();
    let mut next = dock.clone();
    next.remove_leaf(source);
    // Collapsing can renumber the target, so resolve it again by its surviving tab.
    let target = next
        .find_tab(&into)
        .ok_or_else(|| panel_not_open(into))?
        .node_path();
    next.leaf_mut(target).map_err(|_| bad_area())?.tabs.extend(tabs);
    next.set_focused_node_and_surface(target);
    *dock = next;
    Ok(())
}

/// Exchanges complete tab stacks, active tabs and scroll positions while keeping both areas'
/// geometry. This is one atomic layout edit.
///
/// # Errors
///
/// `panel_not_open` or `bad_pane_request`; a refused operation leaves `dock` unchanged.
pub fn swap_areas(dock: &mut DockState<Panel>, from: Panel, other: Panel) -> Result<(), WorkspaceError> {
    let _span = tracing::debug_span!("editor.layout_swap").entered();
    let a = dock
        .find_tab(&from)
        .ok_or_else(|| panel_not_open(from))?
        .node_path();
    let b = dock
        .find_tab(&other)
        .ok_or_else(|| panel_not_open(other))?
        .node_path();
    if a == b {
        return Err(bad_area());
    }
    let first = dock.leaf(a).map_err(|_| bad_area())?.clone();
    let second = dock.leaf(b).map_err(|_| bad_area())?.clone();
    let mut next = dock.clone();
    for (path, source) in [(a, second), (b, first)] {
        let leaf = next.leaf_mut(path).map_err(|_| bad_area())?;
        leaf.tabs = source.tabs;
        leaf.active = source.active;
        leaf.scroll = source.scroll;
    }
    next.set_focused_node_and_surface(b);
    *dock = next;
    Ok(())
}

#[derive(Resource, Clone)]
struct AreaSnapshot(DockState<Panel>);

/// The dock as last drawn (menus drawn outside the dock read it).
pub(crate) fn area_snapshot(world: &World) -> Option<&DockState<Panel>> {
    world.get_resource::<AreaSnapshot>().map(|snapshot| &snapshot.0)
}

/// The focused tab group's shown tab.
#[must_use]
pub fn focused_tab(dock: &DockState<Panel>) -> Option<Panel> {
    let path = dock.focused_leaf()?;
    let leaf = dock.leaf(path).ok()?;
    leaf.tabs.get(leaf.active.0).copied()
}

/// The shown tab of the tab group under `pos` (a floating window over the main surface wins).
#[must_use]
pub fn tab_at(dock: &DockState<Panel>, pos: egui::Pos2) -> Option<Panel> {
    let mut hit = None;
    for (path, leaf) in dock.iter_leaves() {
        if leaf.rect.is_finite() && leaf.rect.contains(pos) {
            let shown = leaf.tabs.get(leaf.active.0).copied();
            if !path.surface.is_main() {
                return shown;
            }
            hit = hit.or(shown);
        }
    }
    hit
}

/// Adds `panel` to the tab group of `near` (else the focused group) and brings it forward; a
/// panel open elsewhere moves.
///
/// # Errors
///
/// `panel_not_open` when `near` has no tab, `bad_pane_request` when `near` is `panel` itself.
pub fn add_tab(dock: &mut DockState<Panel>, panel: Panel, near: Option<Panel>) -> Result<(), WorkspaceError> {
    if near == Some(panel) {
        // Already in that group: just bring it forward.
        let path = dock.find_tab(&panel).ok_or_else(|| panel_not_open(panel))?;
        let _ = dock.set_active_tab(path);
        return Ok(());
    }
    if let Some(near) = near
        && dock.find_tab(&near).is_none()
    {
        return Err(panel_not_open(near));
    }
    if let Some(path) = dock.find_tab(&panel) {
        dock.remove_tab(path);
    }
    match near.and_then(|near| dock.find_tab(&near)) {
        Some(near_path) => {
            let node = near_path.node_path();
            if let Ok(leaf) = dock.leaf_mut(node) {
                leaf.tabs.push(panel);
                leaf.active = egui_dock::TabIndex(leaf.tabs.len() - 1);
            }
            dock.set_focused_node_and_surface(node);
        }
        None => dock.push_to_focused_leaf(panel),
    }
    Ok(())
}

/// Puts `to` where the tab `from` is and shows it; `to` open elsewhere moves (it is never in two
/// places).
///
/// # Errors
///
/// `panel_not_open` when `from` has no tab.
pub fn replace_tab(dock: &mut DockState<Panel>, from: Panel, to: Panel) -> Result<(), WorkspaceError> {
    if dock.find_tab(&from).is_none() {
        return Err(panel_not_open(from));
    }
    if from == to {
        return Ok(());
    }
    if let Some(path) = dock.find_tab(&to) {
        dock.remove_tab(path);
    }
    let path = dock.find_tab(&from).ok_or_else(|| panel_not_open(from))?;
    if let Ok(leaf) = dock.leaf_mut(path.node_path()) {
        if let Some(slot) = leaf.tabs.get_mut(path.tab.0) {
            *slot = to;
        }
        leaf.active = path.tab;
    }
    dock.set_focused_node_and_surface(path.node_path());
    Ok(())
}

/// What a pressed Escape does with the full-screen viewport in the picture: a focused panel keeps
/// it, a running play session stops first (full screen stays), then full screen ends, then the
/// editor asks to close.
#[must_use]
pub fn escape_action_full(
    session_active: bool,
    panel_wants_keyboard: bool,
    fullscreen: bool,
) -> crate::shell::EscapeAction {
    use crate::shell::EscapeAction;
    match crate::shell::escape_action(session_active, panel_wants_keyboard) {
        EscapeAction::Close if fullscreen => EscapeAction::LeaveFullscreen,
        other => other,
    }
}

/// Whether the world shows the full-screen viewport (for the window host's Escape).
#[must_use]
pub fn fullscreen_in(world: &World) -> bool {
    world.get_resource::<ViewStatus>().is_some_and(|s| s.fullscreen)
}

/// The built-in Ctrl+Space and F11 when the user has not rebound them (a user binding runs
/// through the palette's shortcut dispatch). Not while a text field has the keyboard.
/// `hovered` is the shown tab of the group under the pointer: Ctrl+Space maximizes it (else the
/// focused tab); the menu, palette and agent routes always take the focused tab.
pub fn handle_view_keys(ctx: &egui::Context, world: &mut World, hovered: Option<Panel>) {
    if ctx.text_edit_focused() {
        return;
    }
    for (id, request) in [
        (MAXIMIZE_COMMAND, ViewRequest::ToggleMaximize(hovered)),
        (FULLSCREEN_COMMAND, ViewRequest::ToggleFullscreen),
    ] {
        let user_bound = world
            .get_resource::<crate::command_palette::CommandKeymap>()
            .is_some_and(|k| k.bindings.contains_key(id));
        if user_bound {
            continue;
        }
        let chord = if id == MAXIMIZE_COMMAND {
            MAXIMIZE_CHORD
        } else {
            FULLSCREEN_CHORD
        };
        if ctx.input_mut(|i| i.consume_shortcut(&chord.shortcut())) {
            ViewRequests::push(world, request);
        }
    }
}

/// Ctrl+Space, the built-in chord of [`MAXIMIZE_COMMAND`] (the palette lists the same text).
pub const MAXIMIZE_CHORD: crate::command_palette::KeyChord = crate::command_palette::KeyChord {
    command: true,
    shift: false,
    alt: false,
    key: egui::Key::Space,
};

/// F11, the built-in chord of [`FULLSCREEN_COMMAND`].
pub const FULLSCREEN_CHORD: crate::command_palette::KeyChord = crate::command_palette::KeyChord {
    command: false,
    shift: false,
    alt: false,
    key: egui::Key::F11,
};

/// The palette commands of this module (`editor.command { run }`): maximize, full screen and
/// `workspace.<id>`. Returns the status line, `None` for another id.
pub fn run_command(world: &mut World, id: &str) -> Option<String> {
    run_command_with_status(world, id, true)
}

fn workspace_status(title: &str) -> String {
    tr!(
        "ed-workspaces-workspace-status",
        "{ $title } workspace",
        title = title
    )
}

/// Runs the same request with localized UI status or source-language protocol status (spec 126 § 3.2).
pub(crate) fn run_command_with_status(world: &mut World, id: &str, localized: bool) -> Option<String> {
    let text = |message: crate::l10n::EdStr| {
        if localized {
            message.text()
        } else {
            message.en.to_owned()
        }
    };
    let (request, line) = match id {
        MAXIMIZE_COMMAND => (
            ViewRequest::ToggleMaximize(None),
            text(ed_str!(
                "ed-workspaces-maximize-command-status",
                "Maximize or restore the panel"
            )),
        ),
        FULLSCREEN_COMMAND => (
            ViewRequest::ToggleFullscreen,
            text(ed_str!(
                "ed-workspaces-fullscreen-command-status",
                "Full-screen viewport"
            )),
        ),
        _ => {
            let workspace = id.strip_prefix(WORKSPACE_COMMAND_PREFIX)?;
            if let Some(name) = workspace.strip_prefix(USER_WORKSPACE_PREFIX) {
                // A user workspace (KI-ED-065): only one whose layout file exists. Its name is
                // the user's text, never translated.
                if !workspace_entries_in(world)
                    .iter()
                    .any(|entry| entry.id == workspace)
                {
                    return Some(if localized {
                        tr!(
                            "ed-workspaces-no-workspace-named",
                            "No workspace named { $name }",
                            name = name
                        )
                    } else {
                        format!("No workspace named {name}")
                    });
                }
                (
                    ViewRequest::SetWorkspace(workspace.to_owned()),
                    if localized {
                        workspace_status(name)
                    } else {
                        format!("{name} workspace")
                    },
                )
            } else {
                let workspace = built_in_workspace(workspace)?;
                (
                    ViewRequest::SetWorkspace(workspace.id.to_owned()),
                    if localized {
                        workspace_status(&workspace.title_text())
                    } else {
                        // Protocol text stays English, independent of the drawing thread's locale.
                        format!("{} workspace", workspace.title)
                    },
                )
            }
        }
    };
    ViewRequests::push(world, request);
    Some(line)
}

// ---------------------------------------------------------------------------------------------
// GUI: the toolbar switcher, the View menu, the add-tab popup and the tab context menu

/// The workspace switcher (the main toolbar's right end and View ▸ Workspace): one selectable
/// row per workspace; picking one queues the switch.
pub fn workspace_switcher(ui: &mut egui::Ui, world: &mut World) {
    let current = world
        .get_resource::<ViewStatus>()
        .map_or_else(|| LEVEL_WORKSPACE.to_owned(), |s| s.workspace.clone());
    // The label comes from the id: the layouts folder is listed only while the list is open
    // (bounded per-frame work, ADR-7752 (3)).
    let shown = current
        .strip_prefix("extension:")
        .and_then(|id| crate::extension::context::live_workspaces(world).find(|(_, desc)| desc.id == id))
        .map_or_else(
            || workspace_label(&current),
            |(_, desc)| extension_label(&desc.title),
        );
    egui::ComboBox::from_id_salt("editor-workspace-switcher")
        .selected_text(tr!(
            "ed-workspaces-workspace",
            "Workspace: { $shown }",
            shown = shown
        ))
        .show_ui(ui, |ui| {
            for entry in workspace_entries_in(world) {
                // A built-in row in the editor's language; a user or extension workspace by its own
                // name. `entry.title` stays English for `editor.workspace_list` (spec 126 § 3.2).
                let title = built_in_workspace(&entry.id)
                    .map_or_else(|| entry.title.clone(), BuiltInWorkspace::title_text);
                let label = if entry.extension.is_some() {
                    extension_label(&title)
                } else {
                    title
                };
                // `editor.workspace_set { id }`.
                if ui.selectable_label(entry.id == current, label).clicked() {
                    queue_ui(ui, world, ViewRequest::SetWorkspace(entry.id.clone()));
                }
            }
        })
        .response
        .on_hover_text(tr!(
            "ed-workspaces-switch-workspace-a-layout-and",
            "Switch workspace: a layout and the panels it opens (open documents stay open)"
        ))
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, true, "Workspace"));
}

/// An extension workspace's switcher label: its own name, marked as an extension's.
fn extension_label(title: &str) -> String {
    tr!(
        "ed-workspaces-extension-workspace",
        "{ $title } (extension)",
        title = title
    )
}

pub(crate) fn queue_ui(ui: &egui::Ui, world: &mut World, request: ViewRequest) {
    if crate::mode2d::first_apply_this_frame(ui.ctx(), ui.id().with(format!("workspace:{request:?}"))) {
        ViewRequests::push(world, request);
    }
}

/// Workspace mode selector and the active mode's panel toolbar. Standard egui controls provide
/// keyboard operation, theme colors and appearance scaling.
pub fn mode_toolbar(ui: &mut egui::Ui, world: &mut World) {
    let status = world.get_resource::<ViewStatus>().cloned().unwrap_or_default();
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_id_salt("workspace-mode")
            .selected_text(tr!(
                "ed-workspaces-mode",
                "Mode: { $title }",
                title = status.mode.title()
            ))
            .show_ui(ui, |ui| {
                for mode in EditorMode::ALL {
                    if crate::agent_parity::action_button_text(
                        ui,
                        &crate::agent_parity::VIEW_WORKSPACE,
                        mode.title(),
                    )
                    .clicked()
                    {
                        queue_ui(
                            ui,
                            world,
                            ViewRequest::SetWorkspaceMode {
                                id: status.workspace.clone(),
                                mode: *mode,
                            },
                        );
                        ui.close();
                    }
                }
            })
            .response
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::ComboBox, true, "Editor mode"));
        ui.separator();
        for panel in status.mode.panels() {
            if crate::feature_profiles::panel_hidden(world, *panel) {
                continue;
            }
            if crate::agent_parity::action_button_text(
                ui,
                &crate::agent_parity::WORKSPACE_TOOL,
                panel.display_title(),
            )
            .clicked()
                && crate::mode2d::first_apply_this_frame(ui.ctx(), ui.id().with(("mode-tool", panel.id())))
            {
                LayoutRequests::push(world, LayoutRequest::Open(*panel));
            }
        }
    });
}

/// The View menu's layout section: Workspace, Layouts (save, switch, rename, delete), Maximize,
/// Full-screen viewport and Panels. `hidden` names panels the feature profile hides. Returns a
/// status line.
pub fn view_menu(ui: &mut egui::Ui, world: &mut World, naming: &mut LayoutNaming) -> Option<String> {
    use crate::agent_parity::{
        VIEW_FULLSCREEN_VIEWPORT, VIEW_MAXIMIZE_PANEL, VIEW_NAMED_LAYOUTS, VIEW_PANELS, VIEW_WORKSPACE,
        action_button_text, action_enabled, action_menu_item, menu,
    };
    let mut toast = None;
    menu(ui, VIEW_WORKSPACE.label, |ui| {
        let current = world
            .get_resource::<ViewStatus>()
            .map_or_else(|| LEVEL_WORKSPACE.to_owned(), |s| s.workspace.clone());
        // Built in: one registered item each (`editor.menu_list` lists them).
        for workspace in BUILT_IN_WORKSPACES {
            if action_enabled(
                ui,
                current != workspace.id,
                &VIEW_WORKSPACE,
                Some(workspace.title_text()),
            )
            .on_hover_text(workspace.description_text())
            .clicked()
            {
                queue_ui(ui, world, ViewRequest::SetWorkspace(workspace.id.to_owned()));
                ui.close();
            }
        }
        // The user's workspace layouts (`editor.workspace_set { id: "user:<name>" }`).
        for entry in workspace_entries_in(world).into_iter().filter(|e| !e.built_in) {
            if ui
                .selectable_label(
                    entry.id == current,
                    if entry.extension.is_some() {
                        extension_label(&entry.title)
                    } else {
                        entry.title.clone()
                    },
                )
                .clicked()
            {
                queue_ui(ui, world, ViewRequest::SetWorkspace(entry.id.clone()));
                ui.close();
            }
        }
    });
    menu(ui, VIEW_NAMED_LAYOUTS.label, |ui| {
        toast = layouts_menu(ui, world, naming)
    });
    if action_menu_item(ui, &VIEW_MAXIMIZE_PANEL).clicked() {
        ViewRequests::push(world, ViewRequest::ToggleMaximize(None));
        ui.close();
    }
    if action_menu_item(ui, &VIEW_FULLSCREEN_VIEWPORT).clicked() {
        ViewRequests::push(world, ViewRequest::ToggleFullscreen);
        ui.close();
    }
    menu(ui, VIEW_PANELS.label, |ui| {
        egui::ScrollArea::vertical().max_height(360.0).show(ui, |ui| {
            for panel in crate::editor_layout::BUILT_IN_PANELS {
                if crate::feature_profiles::panel_hidden(world, *panel) {
                    continue;
                }
                // `editor.layout_apply { open }`.
                let row = action_button_text(ui, &VIEW_PANELS, panel.display_title());
                crate::ui_routes::note_row(*panel, &row);
                if row.clicked() {
                    LayoutRequests::push(world, LayoutRequest::Open(*panel));
                    ui.close();
                }
            }
        });
    });
    toast
}

/// The text fields of View ▸ Layouts (kept by the shell between frames).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayoutNaming {
    /// The name to save the current layout under.
    pub new_name: String,
    /// Save it as a workspace.
    pub as_workspace: bool,
    /// The new name typed for a rename.
    pub rename_to: String,
}

fn layouts_menu(ui: &mut egui::Ui, world: &mut World, naming: &mut LayoutNaming) -> Option<String> {
    let dir = layout_dir_of(world);
    let mut toast = None;
    ui.horizontal(|ui| {
        ui.add(
            crate::controls::floor_singleline(ui, &mut naming.new_name)
                .hint_text(tr!("ed-workspaces-layout-name", "Layout name"))
                .desired_width(160.0),
        )
        .on_hover_text(tr!(
            "ed-workspaces-name-for-the-current-layout",
            "Name for the current layout"
        ));
        // `editor.layout_save_named { name, workspace }`.
        ui.checkbox(
            &mut naming.as_workspace,
            tr!("ed-workspaces-workspace-2", "Workspace"),
        );
        if crate::agent_parity::action_enabled(
            ui,
            dir.is_some(),
            &crate::agent_parity::VIEW_NAMED_LAYOUTS,
            Some("Save".to_owned()),
        )
        .clicked()
            && let Some(dir) = &dir
        {
            toast = Some(
                match save_current(world, dir, &naming.new_name, naming.as_workspace) {
                    Ok(saved) => tr!(
                        "ed-workspaces-layout-saved",
                        "Layout saved as { $name }",
                        name = saved.name
                    ),
                    Err(err) => tr!(
                        "ed-workspaces-layout-not-saved",
                        "Layout not saved: { $error }",
                        error = err
                    ),
                },
            );
        }
    });
    if let Some(message) = import_button(ui, dir.as_deref()) {
        toast = Some(message);
    }
    let Some(dir) = dir else {
        // No saved layouts to put Export beside: one disabled row keeps the drawn menu
        // equal to `menu_tree` (`the_drawn_menus_are_the_menu_list`).
        let _ =
            crate::agent_parity::action_enabled(ui, false, &crate::agent_parity::VIEW_LAYOUT_EXPORT, None);
        ui.weak(tr!(
            "ed-workspaces-no-user-config-directory-named",
            "No user config directory: named layouts are not saved"
        ));
        return toast;
    };
    ui.separator();
    let layouts = list_named_layouts(&dir);
    if layouts.is_empty() {
        ui.weak(tr!("ed-workspaces-no-named-layouts-yet", "No named layouts yet"));
        // The same single Export row as the menu list. With saved layouts, each row draws it.
        let _ =
            crate::agent_parity::action_enabled(ui, false, &crate::agent_parity::VIEW_LAYOUT_EXPORT, None);
    }
    ui.add(
        crate::controls::floor_singleline(ui, &mut naming.rename_to)
            .hint_text(tr!("ed-workspaces-new-name-for-rename", "New name (for Rename)"))
            .desired_width(160.0),
    )
    .on_hover_text(tr!(
        "ed-workspaces-type-a-new-name-then",
        "Type a new name, then pick Rename on a layout"
    ));
    for layout in layouts {
        ui.horizontal(|ui| {
            let label = if layout.workspace {
                format!("{} (workspace)", layout.name)
            } else {
                layout.name.clone()
            };
            // `editor.layout_apply_named { name }`.
            if ui
                .button(label)
                .on_hover_text(tr!("ed-workspaces-show-this-layout", "Show this layout"))
                .clicked()
            {
                toast = Some(match apply_named(world, &dir, &layout.name) {
                    Ok(_) => tr!(
                        "ed-workspaces-layout-applied",
                        "Layout { $name }",
                        name = layout.name
                    ),
                    Err(err) => tr!(
                        "ed-workspaces-layout-not-applied",
                        "Layout not applied: { $error }",
                        error = err
                    ),
                });
            }
            // `editor.layout_save_named { name, rename_from }`.
            if ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-workspaces-rename", "Rename"),
                ))
                .clicked()
            {
                toast = Some(match rename_named_layout(&dir, &layout.name, &naming.rename_to) {
                    Ok(renamed) => tr!(
                        "ed-workspaces-layout-renamed",
                        "Renamed to { $name }",
                        name = renamed.name
                    ),
                    Err(err) => tr!(
                        "ed-workspaces-layout-not-renamed",
                        "Not renamed: { $error }",
                        error = err
                    ),
                });
            }
            if let Some(message) = export_button(ui, &dir, &layout) {
                toast = Some(message);
            }
            // `editor.layout_delete { name }`.
            if ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-workspaces-delete", "Delete"),
                ))
                .clicked()
            {
                toast = Some(match delete_named_layout(&dir, &layout.name) {
                    Ok(_) => tr!(
                        "ed-workspaces-layout-deleted",
                        "Deleted layout { $name }",
                        name = layout.name
                    ),
                    Err(err) => tr!(
                        "ed-workspaces-layout-not-deleted",
                        "Not deleted: { $error }",
                        error = err
                    ),
                });
            }
        });
    }
    toast
}

fn layout_file_filter() -> String {
    tr!("ed-workspaces-editor-layout-files", "Editor layout files")
}

/// View ▸ Layouts ▸ Import…: picks a layout file and saves it under its name
/// (`editor.layout_import { path }`). Disabled when `dir` is absent (no per-user files).
fn import_button(ui: &mut egui::Ui, dir: Option<&Path>) -> Option<String> {
    let clicked = crate::agent_parity::action_enabled(
        ui,
        dir.is_some(),
        &crate::agent_parity::VIEW_LAYOUT_IMPORT,
        None,
    )
    .on_hover_text(tr!(
        "ed-workspaces-import-a-layout-file",
        "Save a layout file from another machine as a named layout"
    ))
    .clicked();
    let dir = dir?;
    if !clicked {
        return None;
    }
    let path = crate::file_dialog::FileDialog::new()
        .set_title(tr!("ed-workspaces-import-layout", "Import layout"))
        .add_filter(layout_file_filter(), &["ron"])
        .pick_file()?;
    Some(match import_layout_file(dir, &path, None, None, false) {
        Ok(saved) => tr!(
            "ed-workspaces-layout-imported",
            "Layout imported as { $name }",
            name = saved.name
        ),
        Err(err) => tr!(
            "ed-workspaces-layout-not-imported",
            "Layout not imported: { $error }",
            error = err
        ),
    })
}

/// View ▸ Layouts ▸ Export… beside a layout: writes it to a picked file
/// (`editor.layout_export { name, path }`).
fn export_button(ui: &mut egui::Ui, dir: &Path, layout: &NamedLayout) -> Option<String> {
    let clicked =
        crate::agent_parity::action_enabled(ui, true, &crate::agent_parity::VIEW_LAYOUT_EXPORT, None)
            .on_hover_text(tr!(
                "ed-workspaces-export-this-layout",
                "Write this layout to a file to use on another machine"
            ))
            .clicked();
    if !clicked {
        return None;
    }
    let path = crate::file_dialog::FileDialog::new()
        .set_title(tr!("ed-workspaces-export-layout", "Export layout"))
        .set_file_name(export_file_name(layout))
        .add_filter(layout_file_filter(), &["ron"])
        .save_file()?;
    Some(match export_named_layout(dir, &layout.name, &path) {
        Ok(_) => tr!(
            "ed-workspaces-layout-exported",
            "Layout { $name } exported",
            name = layout.name.clone()
        ),
        Err(err) => tr!(
            "ed-workspaces-layout-not-exported",
            "Layout not exported: { $error }",
            error = err
        ),
    })
}

/// Saves the shown layout (the published snapshot) as `name`.
///
/// # Errors
///
/// `no_layout` before the first frame, or [`save_named_layout`]'s errors.
pub fn save_current(
    world: &World,
    dir: &Path,
    name: &str,
    workspace: bool,
) -> Result<NamedLayout, WorkspaceError> {
    let doc = world
        .get_resource::<LayoutSnapshot>()
        .map(|s| s.doc.clone())
        .ok_or_else(|| WorkspaceError::new("no_layout", "the editor window has not drawn a layout yet"))?;
    save_named_layout(dir, name, &doc, workspace)
}

/// Reads layout `name`, checks that it builds, and queues it for the next frame.
///
/// # Errors
///
/// [`read_named_layout`]'s errors, or the layout's `layout_*` error.
pub fn apply_named(world: &mut World, dir: &Path, name: &str) -> Result<NamedLayout, WorkspaceError> {
    let (layout, doc) = read_named_layout(dir, name)?;
    let _ = doc.to_dock()?;
    LayoutRequests::push(world, LayoutRequest::Apply(doc));
    Ok(layout)
}

/// The `+` popup of a tab group whose tabs are `tabs`: the group's tabs (pick one to bring it
/// forward; the overflow list of a crowded bar), then every panel to add (hidden ones left out).
pub fn add_popup(ui: &mut egui::Ui, world: &mut World, tabs: &[Panel]) {
    ui.set_min_width(180.0);
    if !tabs.is_empty() {
        ui.weak(tr!("ed-workspaces-tabs-in-this-group", "Tabs in this group"));
        for tab in tabs {
            // `editor.panel_replace { to, near }` with `to` already here brings it forward.
            if ui.button(tab.display_title()).clicked() {
                queue_ui(ui, world, ViewRequest::Focus(*tab));
                ui.close();
            }
        }
        ui.separator();
    }
    if let Some(first) = tabs.first().copied() {
        // Join and Swap act on the whole group; Move to moves the group's shown tab.
        let shown = area_snapshot(world)
            .and_then(|dock| {
                let path = dock.find_tab(&first)?.node_path();
                let leaf = dock.leaf(path).ok()?;
                leaf.tabs.get(leaf.active.0).copied()
            })
            .unwrap_or(first);
        area_menu(ui, world, shown);
    }
    ui.weak(tr!("ed-workspaces-add-panel", "Add panel"));
    egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
        for panel in crate::editor_layout::BUILT_IN_PANELS {
            if tabs.contains(panel) || crate::feature_profiles::panel_hidden(world, *panel) {
                continue;
            }
            // `editor.panel_replace { to, near }`.
            if ui.button(panel.display_title()).clicked() {
                queue_ui(
                    ui,
                    world,
                    ViewRequest::AddTab {
                        panel: *panel,
                        near: tabs.first().copied(),
                    },
                );
                ui.close();
            }
        }
    });
}

/// The add popup's pick: the same request `editor.panel_replace { to, near }` queues.
pub fn pick_add(world: &mut World, panel: Panel, near: Option<Panel>) {
    ViewRequests::push(world, ViewRequest::AddTab { panel, near });
}

/// The context menu of tab `tab`: Replace with ▸ (every other panel) and Maximize.
pub fn tab_context_menu(ui: &mut egui::Ui, world: &mut World, tab: Panel) {
    area_menu(ui, world, tab);
    crate::agent_parity::menu(ui, "Replace with", |ui| {
        egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for panel in crate::editor_layout::BUILT_IN_PANELS {
                if *panel == tab || crate::feature_profiles::panel_hidden(world, *panel) {
                    continue;
                }
                // `editor.panel_replace { from, to }`.
                if ui.button(panel.display_title()).clicked() {
                    queue_ui(
                        ui,
                        world,
                        ViewRequest::Replace {
                            from: tab,
                            to: *panel,
                        },
                    );
                    ui.close();
                }
            }
        });
    });
    // `editor.maximize_panel { panel }`.
    if ui
        .button(tr!("ed-workspaces-maximize-ctrl-space", "Maximize (Ctrl+Space)"))
        .clicked()
    {
        ViewRequests::push(world, ViewRequest::ToggleMaximize(Some(tab)));
        ui.close();
    }
    // `editor.layout_apply { hide }`: remembers the tab's exact dock slot for reopening.
    if crate::agent_parity::action_button_text(
        ui,
        &crate::agent_parity::VIEW_PANELS,
        tr!("ed-workspaces-hide-panel", "Hide panel"),
    )
    .clicked()
    {
        LayoutRequests::push(world, LayoutRequest::Hide(tab));
        ui.close();
    }
}

fn area_menu(ui: &mut egui::Ui, world: &mut World, tab: Panel) {
    let groups = world.get_resource::<DockGroups>().cloned().unwrap_or_default();
    let own = groups
        .groups
        .iter()
        .find(|(_, tabs)| tabs.contains(&tab))
        .map(|(key, _)| *key);
    let neighbors = own
        .and_then(|key| groups.neighbors.get(&key))
        .cloned()
        .unwrap_or_default();
    crate::agent_parity::menu(ui, "Join with neighbor", |ui| {
        for into in neighbors {
            if crate::agent_parity::action_button_text(
                ui,
                &crate::agent_parity::WORKSPACE_JOIN,
                into.display_title(),
            )
            .clicked()
            {
                queue_ui(ui, world, ViewRequest::Join { from: tab, into });
                ui.close();
            }
        }
    });
    crate::agent_parity::menu(ui, "Swap with", |ui| {
        for (key, tabs) in &groups.groups {
            if Some(*key) == own {
                continue;
            }
            if let Some(other) = tabs.first().copied()
                && crate::agent_parity::action_button_text(
                    ui,
                    &crate::agent_parity::WORKSPACE_SWAP,
                    other.display_title(),
                )
                .clicked()
            {
                queue_ui(ui, world, ViewRequest::Swap { from: tab, other });
                ui.close();
            }
        }
    });
    crate::dock_targets::move_menu(ui, world, tab);
}

/// The context menu's Replace with pick: the same request `editor.panel_replace { from, to }`
/// queues.
pub fn pick_replace(world: &mut World, from: Panel, to: Panel) {
    ViewRequests::push(world, ViewRequest::Replace { from, to });
}

fn groups_fingerprint(dock: &DockState<Panel>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    crate::editor_layout::dock_fingerprint(dock).hash(&mut hasher);
    crate::editor_layout::dock_extras_fingerprint(dock).hash(&mut hasher);
    for (path, node) in dock.iter_all_nodes() {
        path.hash(&mut hasher);
        match node {
            egui_dock::Node::Horizontal(split) => (0u8, split.fraction.to_bits()).hash(&mut hasher),
            egui_dock::Node::Vertical(split) => (1u8, split.fraction.to_bits()).hash(&mut hasher),
            _ => {}
        }
    }
    hasher.finish()
}

/// The tab groups' tabs by `(surface, node)`, captured before the dock draws so the add popup can
/// list a group's tabs while the dock is borrowed.
#[derive(Resource, Debug, Clone, Default, PartialEq, Eq)]
pub struct DockGroups {
    /// Tabs per group.
    pub groups: BTreeMap<(usize, usize), Vec<Panel>>,
    /// Fingerprint of the captured tabs and split topology on every surface.
    pub fingerprint: u64,
    /// Neighboring areas, represented by their first tab.
    pub neighbors: BTreeMap<(usize, usize), Vec<Panel>>,
}

impl DockGroups {
    /// Captures `dock`'s groups.
    #[must_use]
    pub fn of(dock: &DockState<Panel>) -> Self {
        let _span = tracing::debug_span!("editor.workspace_groups").entered();
        Self {
            neighbors: dock
                .iter_leaves()
                .map(|(path, _)| {
                    let neighbors = dock
                        .iter_leaves()
                        .filter(|(other, _)| neighboring(dock, path, *other))
                        .filter_map(|(_, leaf)| leaf.tabs.first().copied())
                        .collect();
                    ((path.surface.0, path.node.0), neighbors)
                })
                .collect(),
            groups: dock
                .iter_leaves()
                .map(|(path, leaf)| ((path.surface.0, path.node.0), leaf.tabs.clone()))
                .collect(),
            fingerprint: groups_fingerprint(dock),
        }
    }

    /// Recaptures `dock` into `world` when it changed (the fingerprint allocates nothing, so an
    /// unchanged dock costs no allocation per frame).
    pub fn refresh(world: &mut World, dock: &DockState<Panel>) {
        let _span = tracing::trace_span!("editor.workspace_groups_refresh").entered();
        let fingerprint = groups_fingerprint(dock);
        if world
            .get_resource::<Self>()
            .is_some_and(|groups| groups.fingerprint == fingerprint)
        {
            return;
        }
        world.insert_resource(Self::of(dock));
        world.insert_resource(AreaSnapshot(dock.clone()));
    }

    /// The tabs of the group at `path`.
    #[must_use]
    pub fn tabs(&self, path: egui_dock::NodePath) -> &[Panel] {
        self.groups
            .get(&(path.surface.0, path.node.0))
            .map_or(&[], Vec::as_slice)
    }
}

/// The width of the tab-overflow button (`▾`) at the right end of every tab bar (ADR-7753 item 4 as
/// amended by ADR-7902). egui_dock 0.21 has no hook for a second tab-bar button, so the room is the
/// tab bar's right inner margin ([`reserve_overflow_button`]) and the shell draws the button there
/// after the dock ([`tab_overflow_buttons`]).
pub const OVERFLOW_BUTTON_WIDTH: f32 = 24.0;

/// The width of egui_dock's `+` button (its private `TAB_ADD_BUTTON_SIZE` in 0.21), which sits just
/// left of the overflow button and is not part of the tabs' visible strip.
const ADD_BUTTON_WIDTH: f32 = 24.0;

/// Reserves the overflow button's room at the right end of `style`'s tab bars.
pub fn reserve_overflow_button(style: &mut egui_dock::Style) {
    const WIDTH: i8 = OVERFLOW_BUTTON_WIDTH as i8;
    style.tab_bar.inner_margin.right = style.tab_bar.inner_margin.right.saturating_add(WIDTH);
}

/// Reserves room for the accessible add-panel and overflow buttons.
pub fn reserve_tab_buttons(style: &mut egui_dock::Style) {
    reserve_overflow_button(style);
    style.tab_bar.inner_margin.right = style
        .tab_bar
        .inner_margin
        .right
        .saturating_add(ADD_BUTTON_WIDTH as i8);
}

/// The tab buttons drawn this frame and each tab group's hidden tabs, for the overflow button and
/// `editor.tab_overflow`.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct TabStrips {
    /// The egui frame the tab rects belong to.
    pub frame: u64,
    /// Each tab button's rect drawn in [`Self::frame`] (egui_dock's `on_tab_button`).
    pub rects: Vec<(Panel, egui::Rect)>,
    /// The hidden tabs of each tab group drawn last, by `(surface, node)`, in tab order.
    pub hidden: BTreeMap<(usize, usize), Vec<Panel>>,
    /// The tab bar height the dock drew with.
    pub bar_height: f32,
    /// The main window's tab groups as the dock drew them last, for the spoken names of the dock's
    /// own separators, scroll bars and tab bar buttons (`a11y_bridge`).
    pub groups: Vec<GroupChrome>,
}

/// One tab group as the dock drew it: where it is and what a screen reader calls it.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupChrome {
    /// The dock surface the group is on (0 is the main area, others are floating windows).
    pub surface: usize,
    /// The group's rect: its tab bar and its body.
    pub rect: egui::Rect,
    /// The group's tab bar.
    pub bar: egui::Rect,
    /// The title of the group's active tab.
    pub name: String,
}

impl TabStrips {
    /// Records `tab`'s button rect for egui frame `frame` (egui's second pass of a frame replaces the
    /// first pass's rect).
    pub fn note(&mut self, tab: Panel, rect: egui::Rect, frame: u64) {
        if frame != self.frame {
            self.frame = frame;
            self.rects.clear();
        }
        match self.rects.iter_mut().find(|(t, _)| *t == tab) {
            Some(entry) => entry.1 = rect,
            None => self.rects.push((tab, rect)),
        }
    }

    /// The rect drawn for `tab` this frame.
    #[must_use]
    pub fn rect(&self, tab: Panel) -> Option<egui::Rect> {
        self.rects.iter().find(|(t, _)| *t == tab).map(|(_, r)| *r)
    }
}

/// Records a tab button's rect (called from the shell's `on_tab_button`).
pub fn note_tab_rect(world: &mut World, tab: Panel, response: &egui::Response) {
    let frame = response.ctx.cumulative_frame_nr();
    world
        .get_resource_or_insert_with(TabStrips::default)
        .note(tab, response.rect, frame);
    crate::ui_routes::note_tab(tab, response);
}

/// The tabs of `tabs` that are not wholly inside the visible strip `visible` (an x range) of their tab
/// bar: scrolled out or clipped. A tab with no rect this frame (not drawn) counts as hidden.
#[must_use]
pub fn hidden_tabs(tabs: &[Panel], strips: &TabStrips, visible: egui::Rangef) -> Vec<Panel> {
    // Half a point of slack: a tab that ends exactly on the edge is shown.
    const SLACK: f32 = 0.5;
    tabs.iter()
        .copied()
        .filter(|tab| {
            strips
                .rect(*tab)
                .is_none_or(|rect| rect.left() < visible.min - SLACK || rect.right() > visible.max + SLACK)
        })
        .collect()
}

/// egui_dock's tab-bar scroll offset (`LeafNode::scroll`, zero or negative: the tabs move left by
/// its size) that brings `tab` (its rect drawn at offset `scroll`) wholly into `visible`, or the
/// nearest it can when the tab is wider than the strip (its left edge shows).
#[must_use]
pub fn scroll_to_reveal(scroll: f32, tab: egui::Rect, visible: egui::Rangef) -> f32 {
    let mut out = scroll;
    if tab.right() > visible.max {
        out -= tab.right() - visible.max;
    }
    let left = tab.left() + (out - scroll);
    if left < visible.min {
        out += visible.min - left;
    }
    out.min(0.0)
}

/// The tab bar rect of a leaf whose whole rect is `leaf_rect`.
fn tab_bar_rect(leaf_rect: egui::Rect, bar_height: f32) -> egui::Rect {
    egui::Rect::from_min_size(leaf_rect.min, egui::vec2(leaf_rect.width(), bar_height))
}

/// The x range in which a tab bar `bar` shows tabs: the bar less the `+` button and the overflow
/// button at its right end.
#[must_use]
pub fn visible_tab_strip(bar: egui::Rect) -> egui::Rangef {
    egui::Rangef::new(
        bar.left(),
        (bar.right() - OVERFLOW_BUTTON_WIDTH - ADD_BUTTON_WIDTH).max(bar.left()),
    )
}

/// After the dock drew: works out every tab group's hidden tabs ([`TabStrips::hidden`]) and draws
/// the overflow button (`▾`) at the right end of each tab bar, whose menu lists the hidden tabs (pick
/// one to bring it forward, the request `editor.panel_replace { to, near }` queues). A floating
/// window's button goes on that window's layer.
pub fn tab_overflow_buttons(ui: &mut egui::Ui, world: &mut World, dock: &DockState<Panel>, bar_height: f32) {
    tab_buttons(ui, world, dock, bar_height, None);
}

/// Draws the same named, keyboard-operable tab controls in an OS window whose dock is temporarily
/// represented as the main surface. `surface` is its address in the shell's complete dock.
pub fn window_tab_buttons(
    ui: &mut egui::Ui,
    world: &mut World,
    dock: &DockState<Panel>,
    bar_height: f32,
    surface: egui_dock::SurfaceIndex,
) {
    tab_buttons(ui, world, dock, bar_height, Some(surface));
}

fn tab_buttons(
    ui: &mut egui::Ui,
    world: &mut World,
    dock: &DockState<Panel>,
    bar_height: f32,
    window_surface: Option<egui_dock::SurfaceIndex>,
) {
    let mut strips = world.remove_resource::<TabStrips>().unwrap_or_default();
    if let Some(surface) = window_surface {
        strips.hidden.retain(|(s, _), _| *s != surface.0);
    } else {
        strips.hidden.clear();
    }
    strips.bar_height = bar_height;
    if window_surface.is_none() {
        strips.groups.clear();
    }
    for (path, leaf) in dock.iter_leaves() {
        // The main window's groups, which the screen-reader bridge names the dock's controls by.
        if window_surface.is_none()
            && let Some(active) = leaf.tabs.get(leaf.active.0).or_else(|| leaf.tabs.first())
        {
            strips.groups.push(GroupChrome {
                surface: path.surface.0,
                rect: leaf.rect,
                bar: tab_bar_rect(leaf.rect, bar_height),
                name: active.display_title(),
            });
        }
        if leaf.tabs.is_empty() || leaf.rect.width() < OVERFLOW_BUTTON_WIDTH + ADD_BUTTON_WIDTH {
            continue;
        }
        let address = if path.surface.is_main() {
            window_surface.unwrap_or(path.surface)
        } else {
            path.surface
        };
        let bar = tab_bar_rect(leaf.rect, bar_height);
        let hidden = hidden_tabs(&leaf.tabs, &strips, visible_tab_strip(bar));
        let button_rect = egui::Rect::from_min_max(
            egui::pos2(bar.right() - OVERFLOW_BUTTON_WIDTH, bar.top()),
            bar.right_bottom(),
        );
        let layer = if path.surface.0 == 0 {
            ui.layer_id()
        } else {
            match ui.ctx().layer_id_at(button_rect.center()) {
                Some(layer) if layer.order == egui::Order::Middle => layer,
                _ => {
                    strips.hidden.insert((address.0, path.node.0), hidden);
                    continue;
                }
            }
        };
        let add_rect = button_rect.translate(egui::vec2(-ADD_BUTTON_WIDTH, 0.0));
        // The two buttons are a toolbar named after the group, so a screen reader tells each
        // group's "Hidden tabs" and "Add panel" apart as focus enters the group.
        let mut controls = ui.new_child(
            egui::UiBuilder::new()
                .layer_id(layer)
                .max_rect(add_rect.union(button_rect))
                .id_salt(("tab_controls", address.0, path.node.0)),
        );
        let active_tab = leaf
            .tabs
            .get(leaf.active.0)
            .or_else(|| leaf.tabs.first())
            .copied();
        crate::a11y_bridge::region_lazy(&controls, egui::accesskit::Role::Toolbar, || {
            let group = active_tab.map(|tab| tab.display_title()).unwrap_or_default();
            tr!("ed-workspaces-tab-group", "{ $group } tab group", group = group)
        });
        let mut child = controls.new_child(
            egui::UiBuilder::new()
                .layer_id(layer)
                .max_rect(button_rect)
                .id_salt(("tab_overflow", address.0, path.node.0))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        overflow_menu(&mut child, world, &hidden);
        strips.hidden.insert((address.0, path.node.0), hidden);
        let mut add = controls.new_child(
            egui::UiBuilder::new()
                .layer_id(layer)
                .max_rect(add_rect)
                .id_salt(("tab_add", address.0, path.node.0))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let response = add.menu_button("+", |ui| add_popup(ui, world, &leaf.tabs));
        crate::a11y_audit::name_lazy(response.response, egui::WidgetType::Button, || {
            tr!("ed-workspaces-add-panel", "Add panel")
        });
    }
    world.insert_resource(strips);
}

/// The overflow button and its menu: `hidden` (the group's hidden tabs), or a note that none is.
fn overflow_menu(ui: &mut egui::Ui, world: &mut World, hidden: &[Panel]) {
    // `editor.tab_overflow` lists the same tabs.
    let response = ui.menu_button("▾", |ui| {
        ui.set_min_width(160.0);
        if hidden.is_empty() {
            ui.weak(tr!("ed-workspaces-every-tab-is-shown", "Every tab is shown"));
        }
        for tab in hidden {
            // `editor.panel_replace { to, near }` with `to` already here brings it forward.
            if ui.button(tab.display_title()).clicked() {
                queue_ui(ui, world, ViewRequest::Focus(*tab));
                ui.close();
            }
        }
    });
    crate::a11y_audit::name_lazy(response.response, egui::WidgetType::Button, || {
        tr!("ed-workspaces-hidden-tabs", "Hidden tabs")
    });
}

// ---------------------------------------------------------------------------------------------
// Agent methods

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn bad(code: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn dir_or_err(world: &World) -> Result<PathBuf, RpcError> {
    layout_dir_of(world).ok_or_else(|| {
        bad(
            "no_user_config",
            "this editor keeps no per-user files",
            "run the editor binary",
        )
    })
}

fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

/// Resolves a built-in panel id, panel instance id (`outliner#1`) or utility panel tab id
/// (`utility:<id>`) against `world`. When `open_utility` is `true`, an unopened utility panel is
/// loaded via [`crate::utility_panel::open`].
pub(crate) fn resolve_panel_id(world: &mut World, id: &str, open_utility: bool) -> Result<Panel, RpcError> {
    if let Some(uid) = id.strip_prefix(crate::editor_layout::UTILITY_TAB_PREFIX) {
        if let Some(open) = world
            .get_non_send::<crate::utility_panel::UtilityPanels>()
            .and_then(|panels| panels.open.get(uid))
        {
            return Ok(Panel::UtilityPanel(open.id, open.title));
        }
        if open_utility {
            return crate::utility_panel::open(world, uid);
        }
        return crate::editor_layout::panel_of_tab(id).ok_or_else(|| {
            bad(
                "unknown_panel",
                format!("no panel has the id {id:?}"),
                "ids such as viewport, content, utility:starter/rename_with_prefix",
            )
        });
    }
    if id.starts_with(crate::editor_layout::TOOL_VIEW_TAB_PREFIX)
        || id.starts_with(crate::editor_layout::EXTENSION_TAB_PREFIX)
    {
        return crate::editor_layout::panel_of_tab(id).ok_or_else(|| {
            bad(
                "unknown_panel",
                format!("no panel has the id {id:?}"),
                "ids such as viewport, content, tool:my-tool, ext:my.panel",
            )
        });
    }
    Panel::from_id(id).ok_or_else(|| {
        bad(
            "unknown_panel",
            format!("no panel has the id {id:?}"),
            "ids such as viewport, content, anim_graph",
        )
    })
}

fn panel_param(
    world: &mut World,
    params: &Value,
    key: &str,
    open_utility: bool,
) -> Result<Option<Panel>, RpcError> {
    match params.get(key).filter(|v| !v.is_null()) {
        None => Ok(None),
        Some(v) => {
            let id = v.as_str().unwrap_or_default();
            resolve_panel_id(world, id, open_utility).map(Some)
        }
    }
}

fn layout_json(layout: &NamedLayout) -> Value {
    json!({ "name": layout.name, "workspace": layout.workspace, "path": layout.path.display().to_string() })
}

fn view_json(world: &World) -> Value {
    let status = world.get_resource::<ViewStatus>().cloned().unwrap_or_default();
    json!({
        "workspace": status.workspace,
        "mode": status.mode.id(),
        "maximized": status.maximized,
        "fullscreen": status.fullscreen,
        "parked": status.parked,
        "pending_requests": world.get_resource::<ViewRequests>().map_or(0, |r| r.pending.len()),
    })
}

/// `editor.layout_list`.
fn layout_list(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let dir = dir_or_err(world)?;
    let layouts: Vec<Value> = list_named_layouts(&dir).iter().map(layout_json).collect();
    Ok(json!({ "layouts": layouts, "dir": dir.display().to_string() }))
}

/// `editor.layout_save_named { name, workspace?, rename_from? }`.
fn layout_save_named(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let dir = dir_or_err(world)?;
    let name = str_param(params, "name").ok_or_else(|| bad("bad_layout_name", "`name` is required", ""))?;
    let saved = match str_param(params, "rename_from") {
        Some(from) => rename_named_layout(&dir, from, name),
        None => {
            let workspace = params.get("workspace").and_then(Value::as_bool).unwrap_or(false);
            save_current(world, &dir, name, workspace)
        }
    }
    .map_err(|e| e.to_rpc())?;
    Ok(
        json!({ "saved": layout_json(&saved), "layouts": list_named_layouts(&dir).iter().map(layout_json).collect::<Vec<_>>() }),
    )
}

/// `editor.layout_apply_named { name }`.
fn layout_apply_named(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let dir = dir_or_err(world)?;
    let name = str_param(params, "name").ok_or_else(|| bad("bad_layout_name", "`name` is required", ""))?;
    let layout = apply_named(world, &dir, name).map_err(|e| e.to_rpc())?;
    Ok(json!({ "queued": layout_json(&layout) }))
}

/// `editor.layout_delete { name }`.
fn layout_delete(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let dir = dir_or_err(world)?;
    let name = str_param(params, "name").ok_or_else(|| bad("bad_layout_name", "`name` is required", ""))?;
    let gone = delete_named_layout(&dir, name).map_err(|e| e.to_rpc())?;
    Ok(
        json!({ "deleted": layout_json(&gone), "layouts": list_named_layouts(&dir).iter().map(layout_json).collect::<Vec<_>>() }),
    )
}

/// `editor.workspace_list`.
fn workspace_list(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let workspaces: Vec<Value> = workspace_entries_in(world)
        .into_iter()
        .map(|entry| {
            let built_in = built_in_workspace(&entry.id);
            json!({
                "id": entry.id,
                "title": entry.title,
                "built_in": entry.built_in,
                "mode": entry.mode.id(),
                "extension": entry.extension,
                "description": built_in.map(|w| w.description),
                "panels": built_in.map(|w| w.panels().iter().map(|p| p.id()).collect::<Vec<_>>()),
                "opens_profiler": built_in.is_some_and(|w| w.opens_profiler),
            })
        })
        .collect();
    let mode_overrides: BTreeMap<String, &'static str> = effective_workspace_modes(world)
        .into_iter()
        .map(|(k, v)| (k, v.id()))
        .collect();
    let mode_layout_overrides: Vec<&'static str> = config_dir_of(world)
        .map(|dir| {
            list_mode_layout_overrides(&dir)
                .into_iter()
                .map(EditorMode::id)
                .collect()
        })
        .unwrap_or_default();
    let mut out = view_json(world);
    out["workspaces"] = json!(workspaces);
    out["mode_overrides"] = json!(mode_overrides);
    out["mode_layout_overrides"] = json!(mode_layout_overrides);
    Ok(out)
}

/// `editor.workspace_set { id }`.
fn workspace_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = str_param(params, "id")
        .ok_or_else(|| bad("unknown_workspace", "`id` is required", "editor.workspace_list"))?;
    let known = id
        .strip_prefix("extension:")
        .is_some_and(|id| crate::extension::context::live_workspaces(world).any(|(_, w)| w.id == id))
        || built_in_workspace(id).is_some()
        || id.strip_prefix(USER_WORKSPACE_PREFIX).is_some_and(|name| {
            layout_dir_of(world)
                .and_then(|dir| find_named_layout(&dir, name))
                .is_some_and(|l| l.workspace)
        });
    if !known {
        return Err(unknown_workspace(id).to_rpc());
    }
    let request = match params.get("mode") {
        None => ViewRequest::SetWorkspace(id.to_owned()),
        Some(value) => {
            let mode = value.as_str().and_then(EditorMode::from_id).ok_or_else(|| {
                bad(
                    "workspace_mode",
                    "mode must be world, terrain, tiles2d, animation, ui_design or modeling",
                    "editor.workspace_list",
                )
            })?;
            ViewRequest::SetWorkspaceMode {
                id: id.to_owned(),
                mode,
            }
        }
    };
    let mode = match &request {
        ViewRequest::SetWorkspaceMode { mode, .. } => *mode,
        _ => workspace_mode(world, id),
    };
    ViewRequests::push(world, request);
    let mut out = view_json(world);
    out["queued"] = json!({ "workspace": id, "mode": mode.id() });
    Ok(out)
}

/// `editor.maximize_panel { panel?, fullscreen? }`.
fn maximize_panel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let panel = panel_param(world, params, "panel", false)?;
    let fullscreen = params.get("fullscreen").and_then(Value::as_bool).unwrap_or(false);
    let open = world.get_resource::<LayoutSnapshot>().is_none_or(|s| {
        panel.is_none_or(|p| {
            let id = crate::editor_layout::tab_id(&p);
            s.doc.panel_ids().contains(&id.as_str())
                || s.doc.floating.iter().any(|w| w.tabs.iter().any(|t| t == &id))
        })
    });
    let status = world.get_resource::<ViewStatus>().cloned().unwrap_or_default();
    if !fullscreen && status.maximized.is_none() && !open {
        return Err(panel.map_or_else(
            || bad("panel_not_open", "no tab to maximize", ""),
            |p| panel_not_open(p).to_rpc(),
        ));
    }
    let request = if fullscreen {
        ViewRequest::ToggleFullscreen
    } else {
        ViewRequest::ToggleMaximize(panel)
    };
    ViewRequests::push(world, request);
    let mut out = view_json(world);
    out["queued"] = json!(if fullscreen { "fullscreen" } else { "maximize" });
    Ok(out)
}

/// `editor.panel_replace { to, from? | near? }`.
fn panel_replace(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let to = panel_param(world, params, "to", true)?
        .ok_or_else(|| bad("bad_pane_request", "`to` is required", "a panel id"))?;
    let from = panel_param(world, params, "from", false)?;
    let near = panel_param(world, params, "near", false)?;
    if from.is_some() && near.is_some() {
        return Err(bad(
            "bad_pane_request",
            "pass `from` (replace) or `near` (add), not both",
            "",
        ));
    }
    let open: Vec<String> = world
        .get_resource::<LayoutSnapshot>()
        .map(|s| {
            let mut ids: Vec<String> = s.doc.panel_ids().iter().map(|id| (*id).to_owned()).collect();
            ids.extend(s.doc.floating.iter().flat_map(|w| w.tabs.iter().cloned()));
            ids
        })
        .unwrap_or_default();
    let check_open = |panel: Panel| -> Result<(), RpcError> {
        let tid = crate::editor_layout::tab_id(&panel);
        if world.contains_resource::<LayoutSnapshot>() && !open.iter().any(|id| id == &tid) {
            return Err(panel_not_open(panel).to_rpc());
        }
        Ok(())
    };
    let to_id = crate::editor_layout::tab_id(&to);
    let queued = match from {
        Some(from) => {
            check_open(from)?;
            pick_replace(world, from, to);
            json!({ "replace": { "from": crate::editor_layout::tab_id(&from), "to": to_id } })
        }
        None => {
            if let Some(near) = near {
                check_open(near)?;
            }
            pick_add(world, to, near);
            json!({ "add": { "panel": to_id, "near": near.map(|p| crate::editor_layout::tab_id(&p)) } })
        }
    };
    let mut out = view_json(world);
    out["queued"] = queued;
    Ok(out)
}

fn snapshot_dock(world: &World) -> Result<DockState<Panel>, RpcError> {
    if let Some(snapshot) = world.get_resource::<AreaSnapshot>() {
        return Ok(snapshot.0.clone());
    }
    world
        .get_resource::<LayoutSnapshot>()
        .ok_or_else(|| {
            bad(
                "no_layout",
                "the editor has not published a layout",
                "draw a frame first",
            )
        })?
        .doc
        .to_dock()
        .map(|(dock, _)| dock)
        .map_err(|e| WorkspaceError::from(e).to_rpc())
}

fn area_param(
    world: &mut World,
    dock: &DockState<Panel>,
    params: &Value,
    key: &str,
) -> Result<Panel, RpcError> {
    let id = str_param(params, key).ok_or_else(|| {
        bad(
            "bad_pane_request",
            format!("`{key}` must be a panel id or area address"),
            "editor.tab_overflow",
        )
    })?;
    if let Some(address) = id.strip_prefix("area:") {
        let path = address
            .split_once(':')
            .and_then(|(s, n)| {
                Some(egui_dock::NodePath::new(
                    egui_dock::SurfaceIndex(s.parse().ok()?),
                    NodeIndex(n.parse().ok()?),
                ))
            })
            .ok_or_else(|| bad_area().to_rpc())?;
        return dock
            .leaf(path)
            .ok()
            .and_then(|leaf| leaf.tabs.first().copied())
            .ok_or_else(|| bad_area().to_rpc());
    }
    let panel = resolve_panel_id(world, id, false)?;
    if dock.find_tab(&panel).is_none() {
        return Err(panel_not_open(panel).to_rpc());
    }
    Ok(panel)
}

fn layout_join(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut candidate = snapshot_dock(world)?;
    let from = area_param(world, &candidate, params, "from")?;
    let into = area_param(world, &candidate, params, "into")?;
    join_areas(&mut candidate, from, into).map_err(|e| e.to_rpc())?;
    ViewRequests::push(world, ViewRequest::Join { from, into });
    Ok(json!({"queued": {"from": params["from"], "into": params["into"]}}))
}

fn layout_swap(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mut candidate = snapshot_dock(world)?;
    let from = area_param(world, &candidate, params, "from")?;
    let other = area_param(world, &candidate, params, "with")?;
    swap_areas(&mut candidate, from, other).map_err(|e| e.to_rpc())?;
    ViewRequests::push(world, ViewRequest::Swap { from, other });
    Ok(json!({"queued": {"from": params["from"], "with": params["with"]}}))
}

/// `editor.panel_move { panel, to }`: `to` is a panel id or area address (the destination group)
/// or `window`.
fn panel_move(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use crate::dock_targets::{MoveTarget, accepted_zones, check_move};
    let mut candidate = snapshot_dock(world)?;
    let panel = area_param_tab(world, &candidate, params, "panel")?;
    let to = match str_param(params, "to") {
        Some("window") => MoveTarget::Window,
        _ => MoveTarget::Area(area_param(world, &candidate, params, "to")?),
    };
    let zone = check_move(&candidate, panel, to).map_err(|e| e.to_rpc())?;
    crate::dock_targets::move_panel(&mut candidate, panel, to).map_err(|e| e.to_rpc())?;
    ViewRequests::push(world, ViewRequest::Move { panel, to });
    Ok(json!({
        "queued": { "panel": panel.id(), "to": params["to"] },
        "zone": zone.id(),
        "accepted": accepted_zones(panel).ids(),
    }))
}

/// A panel id that must have a tab (an area address is refused: a move takes one tab).
fn area_param_tab(
    world: &mut World,
    dock: &DockState<Panel>,
    params: &Value,
    key: &str,
) -> Result<Panel, RpcError> {
    let panel = panel_param(world, params, key, false)?.ok_or_else(|| {
        bad(
            "bad_pane_request",
            format!("`{key}` must be a panel id"),
            "editor.tab_overflow",
        )
    })?;
    if dock.find_tab(&panel).is_none() {
        return Err(panel_not_open(panel).to_rpc());
    }
    Ok(panel)
}

/// `editor.dock_targets { panel }`: every tab group's zone and whether `panel` may move there.
fn dock_targets(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use crate::dock_targets::{MoveTarget, accepted_zones, area_zones, check_move};
    let dock = snapshot_dock(world)?;
    let panel = area_param_tab(world, &dock, params, "panel")?;
    let areas: Vec<Value> = area_zones(&dock)
        .into_iter()
        .filter_map(|(path, zone)| {
            let leaf = dock.leaf(path).ok()?;
            let anchor = leaf.tabs.first().copied()?;
            let own = leaf.tabs.contains(&panel);
            Some(json!({
                "area": format!("area:{}:{}", path.surface.0, path.node.0),
                "zone": zone.id(),
                "tabs": leaf.tabs.iter().map(|t| t.id()).collect::<Vec<_>>(),
                "own": own,
                "accepts": !own && check_move(&dock, panel, MoveTarget::Area(anchor)).is_ok(),
            }))
        })
        .collect();
    // The tab drag in progress, as the last drawn frame showed it.
    let drag = world
        .get_resource::<crate::dock_targets::DockDrag>()
        .and_then(|drag| {
            let (dragged, _) = drag.tab?;
            (drag.pointer.is_some() || !drag.lit.is_empty()).then(|| {
                json!({
                    "panel": dragged.id(),
                    "lit": drag.lit.iter().map(|(s, n)| format!("area:{s}:{n}")).collect::<Vec<_>>(),
                    "over_refusing": drag.over_refusing,
                })
            })
        });
    Ok(json!({
        "panel": panel.id(),
        "accepted": accepted_zones(panel).ids(),
        "areas": areas,
        "window": check_move(&dock, panel, MoveTarget::Window).is_ok(),
        "drag": drag,
    }))
}

fn path_param(params: &Value, key: &str) -> Result<PathBuf, RpcError> {
    str_param(params, key)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| bad("bad_path", format!("`{key}` must be a file path"), ""))
}

/// `editor.layout_export { name, path }`.
fn layout_export(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let dir = dir_or_err(world)?;
    let name = str_param(params, "name").ok_or_else(|| bad("bad_layout_name", "`name` is required", ""))?;
    let path = path_param(params, "path")?;
    let layout = export_named_layout(&dir, name, &path).map_err(|e| e.to_rpc())?;
    Ok(json!({ "exported": layout_json(&layout), "path": path.display().to_string() }))
}

/// `editor.layout_import { path, name?, workspace?, replace? }`.
fn layout_import(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let dir = dir_or_err(world)?;
    let path = path_param(params, "path")?;
    let name = str_param(params, "name");
    let workspace = params.get("workspace").and_then(Value::as_bool);
    let replace = params.get("replace").and_then(Value::as_bool).unwrap_or(false);
    let saved = import_layout_file(&dir, &path, name, workspace, replace).map_err(|e| e.to_rpc())?;
    Ok(
        json!({ "imported": layout_json(&saved), "layouts": list_named_layouts(&dir).iter().map(layout_json).collect::<Vec<_>>() }),
    )
}

/// `editor.tab_overflow`: each tab group's tabs and the ones its bar hides (the overflow button's
/// list, as of the last drawn frame).
fn tab_overflow(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let groups = world.get_resource::<DockGroups>().cloned().unwrap_or_default();
    let strips = world.get_resource::<TabStrips>().cloned().unwrap_or_default();
    let ids = |tabs: &[Panel]| tabs.iter().map(crate::editor_layout::tab_id).collect::<Vec<_>>();
    let out: Vec<Value> = groups
        .groups
        .iter()
        .map(|((surface, node), tabs)| {
            let hidden = strips
                .hidden
                .get(&(*surface, *node))
                .map_or(&[][..], Vec::as_slice);
            json!({
                "surface": surface,
                "node": node,
                "tabs": ids(tabs),
                "hidden": ids(hidden),
            })
        })
        .collect();
    Ok(json!({ "groups": out, "drawn": !strips.rects.is_empty() }))
}

/// This module's agent methods, installed by `agent_ext::all_methods`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    const NAME: ParamSchema = ParamSchema {
        name: "name",
        kind: "string",
        required: true,
        description: "The layout name: 1-64 letters, digits, spaces, - and _ (compared without case).",
    };
    vec![
        (
            MethodSchema {
                name: "editor.layout_list",
                tool: "layout_list",
                description: "The user's named layouts (each a file in the user config's layouts folder), with whether each is a workspace.",
                params: &[],
                result: "{ layouts: [{ name, workspace, path }], dir }",
                mutating: false,
                permission: Permission::Read,
            },
            layout_list as Handler,
        ),
        (
            MethodSchema {
                name: "editor.layout_save_named",
                tool: "layout_save_named",
                description: "Save the shown dock layout under a name (replacing a layout of that name), optionally as a workspace; or rename a saved layout with rename_from.",
                params: &[
                    NAME,
                    ParamSchema {
                        name: "workspace",
                        kind: "boolean",
                        required: false,
                        description: "Save it as a user workspace (listed by editor.workspace_list as user:<name>).",
                    },
                    ParamSchema {
                        name: "rename_from",
                        kind: "string",
                        required: false,
                        description: "Rename this saved layout to `name` instead of saving the shown one.",
                    },
                ],
                result: "{ saved: { name, workspace, path }, layouts }",
                mutating: true,
                permission: Permission::EditScene,
            },
            layout_save_named as Handler,
        ),
        (
            MethodSchema {
                name: "editor.layout_apply_named",
                tool: "layout_apply_named",
                description: "Show a named layout on the next frame (validated now).",
                params: &[NAME],
                result: "{ queued: { name, workspace, path } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            layout_apply_named as Handler,
        ),
        (
            MethodSchema {
                name: "editor.layout_delete",
                tool: "layout_delete",
                description: "Delete a named layout file.",
                params: &[NAME],
                result: "{ deleted: { name, workspace, path }, layouts }",
                mutating: true,
                permission: Permission::EditScene,
            },
            layout_delete as Handler,
        ),
        (
            MethodSchema {
                name: "editor.workspace_list",
                tool: "workspace_list",
                description: "The built-in workspaces, user:<name> saved workspaces and live extension:<id> workspaces, with effective tool modes, persisted mode overrides, extension owners and the current view state.",
                params: &[],
                result: "{ workspace, mode, maximized, fullscreen, parked, pending_requests, mode_overrides, mode_layout_overrides, workspaces: [{ id, title, built_in, mode, extension, description, panels, opens_profiler }] }",
                mutating: false,
                permission: Permission::Read,
            },
            workspace_list as Handler,
        ),
        (
            MethodSchema {
                name: "editor.workspace_set",
                tool: "workspace_set",
                description: "Switch workspace on the next frame. The dock left is parked for this session and edited per-mode layouts and mode overrides persist across restarts; open documents stay open.",
                params: &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: true,
                        description: "A workspace id from editor.workspace_list.",
                    },
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "Persisted mode override: world, terrain, tiles2d, animation, ui_design or modeling.",
                    },
                ],
                result: "the editor.workspace_list view fields plus queued",
                mutating: true,
                permission: Permission::EditScene,
            },
            workspace_set as Handler,
        ),
        (
            MethodSchema {
                name: "editor.maximize_panel",
                tool: "maximize_panel",
                description: "Toggle on the next frame: maximize a tab to the whole dock area (or restore the exact previous dock when one is maximized), or with fullscreen the viewport alone with the editor chrome hidden.",
                params: &[
                    ParamSchema {
                        name: "panel",
                        kind: "string",
                        required: false,
                        description: "The panel id to maximize; omitted takes the focused tab.",
                    },
                    ParamSchema {
                        name: "fullscreen",
                        kind: "boolean",
                        required: false,
                        description: "Toggle the full-screen viewport instead.",
                    },
                ],
                result: "the editor.workspace_list view fields plus queued",
                mutating: true,
                permission: Permission::EditScene,
            },
            maximize_panel as Handler,
        ),
        (
            MethodSchema {
                name: "editor.panel_replace",
                tool: "panel_replace",
                description: "Change a pane's panel on the next frame: with from, put `to` in place of that tab; otherwise add `to` to the tab group of `near` (or the focused group). A panel open elsewhere moves.",
                params: &[
                    ParamSchema {
                        name: "to",
                        kind: "string",
                        required: true,
                        description: "The panel id to show.",
                    },
                    ParamSchema {
                        name: "from",
                        kind: "string",
                        required: false,
                        description: "The tab to replace.",
                    },
                    ParamSchema {
                        name: "near",
                        kind: "string",
                        required: false,
                        description: "A tab of the group to add to.",
                    },
                ],
                result: "the editor.workspace_list view fields plus queued",
                mutating: true,
                permission: Permission::EditScene,
            },
            panel_replace as Handler,
        ),
        (
            MethodSchema {
                name: "editor.layout_join",
                tool: "layout_join",
                description: "Merge neighboring dock areas into the destination tab stack, preserving its active tab. Atomic; validates again when applied.",
                params: &[
                    ParamSchema {
                        name: "from",
                        kind: "string",
                        required: true,
                        description: "A source panel id or area:<surface>:<node> address from editor.tab_overflow.",
                    },
                    ParamSchema {
                        name: "into",
                        kind: "string",
                        required: true,
                        description: "A neighboring destination panel id or area address.",
                    },
                ],
                result: "{ queued: { from, into } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            layout_join as Handler,
        ),
        (
            MethodSchema {
                name: "editor.layout_swap",
                tool: "layout_swap",
                description: "Exchange two dock areas' complete tab stacks and active tabs, preserving geometry. Atomic; validates again when applied.",
                params: &[
                    ParamSchema {
                        name: "from",
                        kind: "string",
                        required: true,
                        description: "A panel id or area:<surface>:<node> address from editor.tab_overflow.",
                    },
                    ParamSchema {
                        name: "with",
                        kind: "string",
                        required: true,
                        description: "A panel id or area address in a different area.",
                    },
                ],
                result: "{ queued: { from, with } }",
                mutating: true,
                permission: Permission::EditScene,
            },
            layout_swap as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tab_overflow",
                tool: "tab_overflow",
                description: "Each tab group's tabs and the ones its crowded tab bar hides (the list of the tab bar's overflow button, as of the last drawn frame). Bring one forward with editor.panel_replace { to, near }.",
                params: &[],
                result: "groups: [{ surface, node, tabs, hidden }], drawn",
                mutating: false,
                permission: Permission::Read,
            },
            tab_overflow as Handler,
        ),
        (
            MethodSchema {
                name: "editor.panel_move",
                tool: "panel_move",
                description: "Move one tab to another dock area or a new floating window, the Move to map of the tab's context menu. The destination's zone (column, row, center or window) must accept the panel (editor.dock_targets lists them). Layout only: not on the undo stack.",
                params: &[
                    ParamSchema {
                        name: "panel",
                        kind: "string",
                        required: true,
                        description: "The panel id of the tab to move.",
                    },
                    ParamSchema {
                        name: "to",
                        kind: "string",
                        required: true,
                        description: "A panel id or area:<surface>:<node> address in the destination area, or window.",
                    },
                ],
                result: "{ queued: { panel, to }, zone, accepted }",
                mutating: true,
                permission: Permission::EditScene,
            },
            panel_move as Handler,
        ),
        (
            MethodSchema {
                name: "editor.dock_targets",
                tool: "dock_targets",
                description: "The dock zones a panel accepts and, for each dock area, its zone and whether the panel may move there (what lights while its tab is dragged), as of the last drawn frame.",
                params: &[ParamSchema {
                    name: "panel",
                    kind: "string",
                    required: true,
                    description: "The panel id of an open tab.",
                }],
                result: "{ panel, accepted, areas: [{ area, zone, tabs, own, accepts }], window, drag: { panel, lit, over_refusing } | null }",
                mutating: false,
                permission: Permission::Read,
            },
            dock_targets as Handler,
        ),
        (
            MethodSchema {
                name: "editor.layout_export",
                tool: "layout_export",
                description: "Write a named layout to a file (the same editor_layout.ron shape, panel instances included) to import on another machine.",
                params: &[
                    NAME,
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "The file to write (replaced when present).",
                    },
                ],
                result: "{ exported: { name, workspace, path }, path }",
                mutating: true,
                permission: Permission::EditScene,
            },
            layout_export as Handler,
        ),
        (
            MethodSchema {
                name: "editor.layout_import",
                tool: "layout_import",
                description: "Save a layout file (from editor.layout_export or another machine) as a named layout. The file must read and build a dock first.",
                params: &[
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "The layout file to read.",
                    },
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: false,
                        description: "The name to save under; default the file's name.",
                    },
                    ParamSchema {
                        name: "workspace",
                        kind: "boolean",
                        required: false,
                        description: "Save as a workspace; default what the file name says, else false.",
                    },
                    ParamSchema {
                        name: "replace",
                        kind: "boolean",
                        required: false,
                        description: "Replace a layout of the same name (default false: layout_exists).",
                    },
                ],
                result: "{ imported: { name, workspace, path }, layouts }",
                mutating: true,
                permission: Permission::EditScene,
            },
            layout_import as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::editor_layout::{LayoutDoc, dock_fingerprint};

    fn dir(label: &str) -> PathBuf {
        regia_test_utils::unique_temp_dir(&format!("workspaces-{label}"))
    }

    /// ADR-7902: the overflow list is the tabs not wholly inside the strip left of the `+` and `▾`
    /// buttons; a tab with no rect this frame counts as hidden.
    #[test]
    fn hidden_tabs_are_the_ones_outside_the_visible_strip() {
        let bar = egui::Rect::from_min_size(egui::pos2(100.0, 0.0), egui::vec2(300.0, 24.0));
        let visible = visible_tab_strip(bar);
        assert_eq!((visible.min, visible.max), (100.0, 352.0));
        let mut strips = TabStrips::default();
        let tab = |x: f32| egui::Rect::from_min_size(egui::pos2(x, 0.0), egui::vec2(80.0, 24.0));
        strips.note(Panel::OutputLog, tab(100.0), 7);
        strips.note(Panel::Layers, tab(180.0), 7);
        strips.note(Panel::Problems, tab(260.0), 7); // ends at 340: shown
        strips.note(Panel::Tests, tab(340.0), 7); // ends at 420: clipped
        let tabs = [
            Panel::OutputLog,
            Panel::Layers,
            Panel::Problems,
            Panel::Tests,
            Panel::Theme,
        ];
        assert_eq!(
            hidden_tabs(&tabs, &strips, visible),
            vec![Panel::Tests, Panel::Theme]
        );
        // Scrolled left by 100: the first tab is out on the left.
        strips.note(Panel::OutputLog, tab(0.0), 7);
        assert_eq!(
            hidden_tabs(&tabs[..1], &strips, visible),
            vec![Panel::OutputLog],
            "a tab scrolled out on the left is hidden too"
        );
        // A new frame forgets the old rects; egui's second pass of a frame replaces, never adds.
        strips.note(Panel::Layers, tab(180.0), 7);
        assert_eq!(strips.rects.len(), 4);
        strips.note(Panel::Layers, tab(180.0), 8);
        assert_eq!(strips.rects.len(), 1);
    }

    #[test]
    fn a_picked_tab_scrolls_wholly_into_the_strip() {
        let visible = egui::Rangef::new(0.0, 200.0);
        let tab = |x: f32, w: f32| egui::Rect::from_min_size(egui::pos2(x, 0.0), egui::vec2(w, 24.0));
        // Past the right end: the bar scrolls left until its right edge shows.
        assert_eq!(scroll_to_reveal(0.0, tab(250.0, 60.0), visible), -110.0);
        // Already shown: no change.
        assert_eq!(scroll_to_reveal(-40.0, tab(20.0, 60.0), visible), -40.0);
        // Out on the left: scrolls right, never past zero.
        assert_eq!(scroll_to_reveal(-100.0, tab(-60.0, 50.0), visible), -40.0);
        assert_eq!(scroll_to_reveal(-10.0, tab(-60.0, 50.0), visible), 0.0);
        // Wider than the strip: its left edge shows.
        assert_eq!(scroll_to_reveal(0.0, tab(300.0, 400.0), visible), -300.0);
    }

    #[test]
    fn the_tab_bar_reserves_the_overflow_button() {
        let mut style = egui_dock::Style::from_egui(&egui::Style::default());
        let before = style.tab_bar.inner_margin.right;
        reserve_overflow_button(&mut style);
        assert_eq!(
            f32::from(style.tab_bar.inner_margin.right - before),
            OVERFLOW_BUTTON_WIDTH
        );
    }

    #[test]
    fn names_are_checked_and_never_hold_the_suffix() {
        assert_eq!(check_layout_name("  My layout-2_b ").unwrap(), "My layout-2_b");
        let long = "x".repeat(65);
        for bad in ["", "   ", "a/b", "a.b", "..", long.as_str(), "é"] {
            assert_eq!(
                check_layout_name(bad).unwrap_err().code,
                "bad_layout_name",
                "{bad:?}"
            );
        }
        assert_eq!(
            parse_file_name("a.workspace.editor_layout.ron"),
            Some(("a".into(), true))
        );
        assert_eq!(parse_file_name("a.editor_layout.ron"), Some(("a".into(), false)));
        assert_eq!(parse_file_name("a.b.editor_layout.ron"), None);
        assert_eq!(parse_file_name("notes.txt"), None);
    }

    #[test]
    fn save_list_rename_delete_named_layouts() {
        let dir = dir("files");
        let doc = LayoutDoc::from_dock(&crate::editor_layout::default_dock());
        assert!(list_named_layouts(&dir).is_empty());
        save_named_layout(&dir, "Wide", &doc, false).unwrap();
        save_named_layout(&dir, "anim", &doc, true).unwrap();
        let names: Vec<(String, bool)> = list_named_layouts(&dir)
            .into_iter()
            .map(|l| (l.name, l.workspace))
            .collect();
        assert_eq!(names, vec![("anim".into(), true), ("Wide".into(), false)]);
        // The same name with another case and flag replaces it (one file per name).
        save_named_layout(&dir, "WIDE", &doc, true).unwrap();
        let all = list_named_layouts(&dir);
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|l| l.name == "WIDE" && l.workspace));
        assert_eq!(
            rename_named_layout(&dir, "anim", "wide").unwrap_err().code,
            "layout_exists"
        );
        let renamed = rename_named_layout(&dir, "anim", "Animating").unwrap();
        assert!(renamed.workspace);
        assert_eq!(read_named_layout(&dir, "animating").unwrap().1, doc);
        assert_eq!(
            delete_named_layout(&dir, "nope").unwrap_err().code,
            "layout_not_found"
        );
        delete_named_layout(&dir, "Animating").unwrap();
        assert_eq!(list_named_layouts(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_built_in_workspace_dock_holds_its_panels_once() {
        for workspace in BUILT_IN_WORKSPACES {
            let dock = workspace.dock();
            let tabs: Vec<Panel> = dock.iter_all_tabs().map(|(_, t)| *t).collect();
            for panel in workspace.panels() {
                assert_eq!(
                    tabs.iter().filter(|t| **t == panel).count(),
                    1,
                    "{} {}",
                    workspace.id,
                    panel.id()
                );
            }
            assert_eq!(tabs.len(), workspace.panels().len(), "{}", workspace.id);
            // The tree survives the layout file.
            let doc = LayoutDoc::from_dock(&dock);
            let (back, _) = doc.to_dock().unwrap();
            assert_eq!(LayoutDoc::from_dock(&back).root, doc.root, "{}", workspace.id);
        }
        assert_eq!(
            BUILT_IN_WORKSPACES.iter().map(|w| w.id).collect::<Vec<_>>(),
            [
                "level",
                "animation",
                "materials",
                "ui",
                "world",
                "cinematics",
                "debug",
                "terrain",
                "tiles2d"
            ]
        );
    }

    /// The toolbar label needs no folder listing and matches
    /// the listed entries' titles.
    #[test]
    fn the_switcher_label_comes_from_the_id() {
        for entry in workspace_entries(None) {
            assert_eq!(workspace_label(&entry.id), entry.title);
        }
        assert_eq!(workspace_label(&format!("{USER_WORKSPACE_PREFIX}Mine")), "Mine");
        assert_eq!(workspace_label("odd"), "odd");
    }

    /// View ▸ Maximize, the palette and the agent take the
    /// focused tab (the pointer rests over some dock group after a menu click); only Ctrl+Space
    /// takes the tab group under the pointer.
    #[test]
    fn maximize_takes_the_focused_tab_and_only_the_key_takes_the_hovered_one() {
        let mut world = World::new();
        let mut views = DockViews::default();
        let mut dock = crate::editor_layout::default_dock();
        // Without a focused group the request falls back to the viewport.
        let focused = focused_tab(&dock).unwrap_or(Panel::Viewport);
        let other = dock
            .iter_all_tabs()
            .map(|(_, tab)| *tab)
            .find(|tab| *tab != focused)
            .expect("a second tab");
        // The menu / palette / agent request: the focused tab, whatever is under the pointer.
        ViewRequests::push(&mut world, ViewRequest::ToggleMaximize(None));
        views.apply_requests(&mut dock, &mut world);
        assert_eq!(views.maximized(), Some(focused));
        ViewRequests::push(&mut world, ViewRequest::ToggleMaximize(None));
        views.apply_requests(&mut dock, &mut world);
        assert_eq!(views.maximized(), None, "the second toggle restores");
        // The key path names the hovered group's tab.
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.events.push(egui::Event::Key {
            key: egui::Key::Space,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::COMMAND,
        });
        let mut output = ctx.run_ui(raw, |ui| handle_view_keys(ui.ctx(), &mut world, Some(other)));
        output.textures_delta.clear();
        assert_eq!(
            world.resource::<ViewRequests>().pending,
            [ViewRequest::ToggleMaximize(Some(other))]
        );
        views.apply_requests(&mut dock, &mut world);
        assert_eq!(views.maximized(), Some(other));
    }

    #[test]
    fn maximize_and_restore_leave_the_dock_unchanged() {
        let mut world = World::new();
        let mut views = DockViews::default();
        let mut dock = crate::editor_layout::default_dock();
        let before = (LayoutDoc::from_dock(&dock), dock_fingerprint(&dock));
        views
            .apply(
                &mut dock,
                &mut world,
                ViewRequest::ToggleMaximize(Some(Panel::Content)),
            )
            .unwrap();
        assert_eq!(views.maximized(), Some(Panel::Content));
        assert_eq!(dock.iter_all_tabs().count(), 1);
        assert_eq!(LayoutDoc::from_dock(views.base_dock(&dock)), before.0);
        views
            .apply(&mut dock, &mut world, ViewRequest::ToggleMaximize(None))
            .unwrap();
        assert_eq!((LayoutDoc::from_dock(&dock), dock_fingerprint(&dock)), before);
        // Full screen: the chrome hides and Escape's request leaves it.
        views
            .apply(&mut dock, &mut world, ViewRequest::ToggleFullscreen)
            .unwrap();
        assert!(views.chrome_hidden());
        views
            .apply(&mut dock, &mut world, ViewRequest::LeaveFullscreen)
            .unwrap();
        assert!(!views.chrome_hidden());
        assert_eq!((LayoutDoc::from_dock(&dock), dock_fingerprint(&dock)), before);
        // A closed panel cannot be maximized.
        assert_eq!(
            views
                .apply(
                    &mut dock,
                    &mut world,
                    ViewRequest::ToggleMaximize(Some(Panel::Preferences)),
                )
                .unwrap_err()
                .code,
            "panel_not_open"
        );
    }

    /// Review v08-editor-l10n-keys-b: command/status text of workspace actions must resolve through
    /// editor l10n too, so pseudo mode exposes missed English just as it does for labels.
    #[test]
    fn workspace_command_and_status_text_follow_pseudo_localization() {
        struct ResetL10n;
        impl Drop for ResetL10n {
            fn drop(&mut self) {
                crate::l10n::with(|state| {
                    let _ = state.localization_mut().set_pseudo(false);
                    let _ = state.set_language(crate::l10n::SOURCE_LOCALE);
                });
            }
        }

        let _reset = ResetL10n;
        crate::l10n::with(|state| {
            let _ = state.set_language(crate::l10n::SOURCE_LOCALE);
            let _ = state.localization_mut().set_pseudo(true);
        });

        let mut world = World::new();
        let maximize = run_command(&mut world, MAXIMIZE_COMMAND).expect("maximize status line");
        assert!(
            !maximize.contains("Maximize") && !maximize.contains("restore") && !maximize.contains("panel"),
            "pseudo mode should expose untranslated maximize status text, got {maximize:?}"
        );
        let fullscreen = run_command(&mut world, FULLSCREEN_COMMAND).expect("fullscreen status line");
        assert!(
            !fullscreen.contains("Full-screen") && !fullscreen.contains("viewport"),
            "pseudo mode should expose untranslated fullscreen status text, got {fullscreen:?}"
        );
        let workspace = run_command(&mut world, "workspace.level").expect("workspace status line");
        assert!(
            !workspace.contains("Level") && !workspace.contains("workspace"),
            "pseudo mode should expose untranslated workspace status text, got {workspace:?}"
        );

        let mut views = DockViews::default();
        let mut dock = crate::editor_layout::default_dock();
        let line = views
            .apply(
                &mut dock,
                &mut world,
                ViewRequest::ToggleMaximize(Some(Panel::Viewport)),
            )
            .expect("maximize request")
            .expect("maximize toast");
        assert!(
            !line.contains("Viewport") && !line.contains("maximized") && !line.contains("restores"),
            "pseudo mode should expose untranslated maximize toast text, got {line:?}"
        );
    }

    #[test]
    fn built_in_chords_match_the_palette_shortcuts() {
        use crate::command_palette::{KeyChord, find};
        assert_eq!(
            KeyChord::parse(find(MAXIMIZE_COMMAND).unwrap().shortcut),
            Some(MAXIMIZE_CHORD)
        );
        assert_eq!(
            KeyChord::parse(find(FULLSCREEN_COMMAND).unwrap().shortcut),
            Some(FULLSCREEN_CHORD)
        );
        for workspace in BUILT_IN_WORKSPACES {
            assert!(
                find(&format!("{WORKSPACE_COMMAND_PREFIX}{}", workspace.id)).is_some(),
                "{}",
                workspace.id
            );
        }
    }

    #[test]
    fn escape_stops_play_before_it_leaves_full_screen() {
        use crate::shell::EscapeAction;
        assert_eq!(escape_action_full(true, false, true), EscapeAction::StopPlay);
        assert_eq!(
            escape_action_full(false, false, true),
            EscapeAction::LeaveFullscreen
        );
        assert_eq!(escape_action_full(false, true, true), EscapeAction::Ignore);
        assert_eq!(escape_action_full(false, false, false), EscapeAction::Close);
    }

    #[test]
    fn add_and_replace_move_a_panel_and_never_duplicate_it() {
        let mut dock = crate::editor_layout::default_dock();
        add_tab(&mut dock, Panel::Preferences, Some(Panel::Outliner)).unwrap();
        let path = dock.find_tab(&Panel::Preferences).unwrap();
        assert_eq!(
            path.node_path(),
            dock.find_tab(&Panel::Outliner).unwrap().node_path()
        );
        // Moving an open panel next to the inspector.
        add_tab(&mut dock, Panel::Content, Some(Panel::Inspector)).unwrap();
        assert_eq!(
            dock.find_tab(&Panel::Content).unwrap().node_path(),
            dock.find_tab(&Panel::Inspector).unwrap().node_path()
        );
        replace_tab(&mut dock, Panel::Inspector, Panel::Terrain).unwrap();
        assert!(dock.find_tab(&Panel::Inspector).is_none());
        assert_eq!(
            dock.iter_all_tabs()
                .filter(|(_, t)| **t == Panel::Terrain)
                .count(),
            1
        );
        assert_eq!(focused_tab(&dock), Some(Panel::Terrain));
        assert_eq!(
            replace_tab(&mut dock, Panel::Inspector, Panel::Kit)
                .unwrap_err()
                .code,
            "panel_not_open"
        );
        assert_eq!(
            add_tab(&mut dock, Panel::Kit, Some(Panel::Inspector))
                .unwrap_err()
                .code,
            "panel_not_open"
        );
    }

    #[test]
    fn drag_dwell_counts_frames_once_per_frame() {
        let mut dwell = TabDwell::default();
        let mut fired = 0;
        for frame in 0..=DWELL_FRAMES + 5 {
            // egui may run the UI twice in a frame: both passes report the same frame number.
            for _ in 0..2 {
                fired += usize::from(dwell.note(Panel::Content, frame));
            }
        }
        assert_eq!(fired, 1);
        // A gap (the pointer left the tab) restarts the count.
        let mut dwell = TabDwell::default();
        assert!(!dwell.note(Panel::Content, 0));
        assert!(!dwell.note(Panel::Content, DWELL_FRAMES + 1));
        // Another tab restarts too.
        for frame in 0..DWELL_FRAMES {
            assert!(!dwell.note(
                if frame.is_multiple_of(2) {
                    Panel::Content
                } else {
                    Panel::OutputLog
                },
                frame
            ));
        }
    }
    #[test]
    fn joins_follow_edges_not_only_siblings_and_reject_diagonal_areas() {
        let mut dock = DockState::new(vec![Panel::Viewport]);
        let [left, right] =
            dock.main_surface_mut()
                .split_right(NodeIndex::root(), 0.5, vec![Panel::Inspector]);
        dock.main_surface_mut()
            .split_below(left, 0.5, vec![Panel::Content]);
        dock.main_surface_mut()
            .split_below(right, 0.5, vec![Panel::Outliner]);
        let before = LayoutDoc::from_dock(&dock);
        assert_eq!(
            join_areas(&mut dock, Panel::Viewport, Panel::Outliner)
                .unwrap_err()
                .code,
            "bad_pane_request"
        );
        assert_eq!(LayoutDoc::from_dock(&dock), before);
        join_areas(&mut dock, Panel::Viewport, Panel::Inspector).unwrap();
        let path = dock.find_tab(&Panel::Inspector).unwrap();
        assert_eq!(
            dock.leaf(path.node_path()).unwrap().tabs,
            vec![Panel::Inspector, Panel::Viewport]
        );
        assert_eq!(dock.iter_leaves().count(), 3);
    }

    #[test]
    fn swap_keeps_geometry_and_moves_active_tabs_across_surfaces() {
        let mut dock = DockState::new(vec![Panel::Viewport, Panel::Content]);
        let window = dock.add_window(vec![Panel::Inspector, Panel::Outliner]);
        let content = dock.find_tab(&Panel::Content).unwrap();
        dock.set_active_tab(content).unwrap();
        let outliner = dock.find_tab(&Panel::Outliner).unwrap();
        dock.set_active_tab(outliner).unwrap();
        let before = LayoutDoc::from_dock(&dock);
        assert_eq!(
            join_areas(&mut dock, Panel::Viewport, Panel::Inspector)
                .unwrap_err()
                .code,
            "bad_pane_request"
        );
        assert_eq!(LayoutDoc::from_dock(&dock), before);
        swap_areas(&mut dock, Panel::Viewport, Panel::Inspector).unwrap();
        assert_eq!(dock.find_tab(&Panel::Viewport).unwrap().surface, window);
        let moved = dock
            .leaf(dock.find_tab(&Panel::Content).unwrap().node_path())
            .unwrap();
        assert_eq!(moved.tabs[moved.active.0], Panel::Content);
        let main = dock.leaf(egui_dock::NodePath::MAIN_ROOT).unwrap();
        assert_eq!(main.tabs[main.active.0], Panel::Outliner);
    }

    #[test]
    fn workspace_ui_requests_apply_once_per_frame() {
        let ctx = egui::Context::default();
        let mut world = World::new();
        let request = ViewRequest::Join {
            from: Panel::Viewport,
            into: Panel::Inspector,
        };
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            queue_ui(ui, &mut world, request.clone());
            queue_ui(ui, &mut world, request.clone());
        });
        output.textures_delta.clear();
        assert_eq!(world.resource::<ViewRequests>().pending, vec![request]);
    }

    /// The error code of an agent error.
    fn code_of(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .map_or_else(|| err.message.clone(), str::to_owned)
    }

    /// Only the built-in workspace that declares a mode owns the mode's layout override file.
    /// `level`, user and extension workspaces own none in any mode; the other built-in World-mode
    /// workspaces own `ws_<workspace>` files.
    #[test]
    fn only_the_declaring_workspace_owns_a_mode_layout_file() {
        let config = dir("mode-owner");
        for (mode, owner) in [
            (EditorMode::Terrain, "terrain"),
            (EditorMode::Tiles2d, "tiles2d"),
            (EditorMode::Animation, "animation"),
            (EditorMode::UiDesign, "ui"),
        ] {
            assert_eq!(mode_layout_workspace(mode), Some(owner));
            assert_eq!(
                workspace_layout_override_path(&config, owner, mode),
                Some(mode_layout_path(&config, mode))
            );
            for other in [
                "level",
                "user:Review",
                "extension:tools",
                "materials",
                "world",
                "debug",
            ] {
                assert_eq!(
                    workspace_layout_override_path(&config, other, mode),
                    None,
                    "{other} in {} mode",
                    mode.id()
                );
            }
        }
        assert_eq!(mode_layout_workspace(EditorMode::World), None);
        assert_eq!(mode_layout_workspace(EditorMode::Modeling), None);
        for id in [
            "materials",
            "animation",
            "ui",
            "world",
            "cinematics",
            "debug",
            "terrain",
            "tiles2d",
        ] {
            assert_eq!(
                workspace_layout_override_path(&config, id, EditorMode::World),
                Some(mode_layout_dir(&config).join(format!("ws_{id}{LAYOUT_FILE_SUFFIX}"))),
                "{id} in World mode"
            );
        }
        for id in [LEVEL_WORKSPACE, "user:Review", "extension:tools"] {
            assert_eq!(
                workspace_layout_override_path(&config, id, EditorMode::World),
                None,
                "{id} in World mode"
            );
        }
        let _ = std::fs::remove_dir_all(&config);
    }

    /// `editor.layout_save { scope: "mode" }` names a file only while the mode's own workspace
    /// is active; a reset lists the override file of the published view, when it exists.
    #[test]
    fn mode_scope_and_reset_follow_the_published_view() {
        let config = dir("mode-scope");
        let mut world = World::new();
        let show = |world: &mut World, workspace: &str, mode: EditorMode| {
            world.insert_resource(ViewStatus {
                workspace: workspace.to_owned(),
                mode,
                ..Default::default()
            });
        };
        for (workspace, mode, message) in [
            (
                LEVEL_WORKSPACE,
                EditorMode::World,
                "World mode has no per-mode layout",
            ),
            ("terrain", EditorMode::World, "World mode has no per-mode layout"),
            (
                "level",
                EditorMode::Modeling,
                "Modeling mode has no per-mode layout",
            ),
            (
                "user:Review",
                EditorMode::Modeling,
                "Modeling mode has no per-mode layout",
            ),
        ] {
            show(&mut world, workspace, mode);
            let err = mode_layout_save_file(&world).expect_err("refused");
            assert_eq!(code_of(&err), "bad_scope", "{workspace}");
            assert_eq!(err.message, message);
        }
        // Another workspace of the mode is refused before its missing user config is.
        show(&mut world, "user:Review", EditorMode::Animation);
        let err = mode_layout_save_file(&world).expect_err("refused");
        assert_eq!(code_of(&err), "bad_scope");
        assert!(err.message.contains("`animation` workspace"), "{}", err.message);
        show(&mut world, "animation", EditorMode::Animation);
        assert_eq!(
            code_of(&mode_layout_save_file(&world).expect_err("no config")),
            "no_user_config"
        );
        world.insert_resource(crate::editor_prefs::EditorConfigPaths::at(&config));
        assert_eq!(
            mode_layout_save_file(&world).expect("the mode's own workspace"),
            mode_layout_path(&config, EditorMode::Animation)
        );
        // The reset's file: the mode's file, a `ws_<workspace>` file, or none.
        assert_eq!(active_layout_override_file(&world), None);
        std::fs::create_dir_all(mode_layout_dir(&config)).unwrap();
        std::fs::write(mode_layout_path(&config, EditorMode::Animation), "x").unwrap();
        assert_eq!(
            active_layout_override_file(&world),
            Some(mode_layout_path(&config, EditorMode::Animation))
        );
        show(&mut world, "materials", EditorMode::World);
        let ws = mode_layout_dir(&config).join(format!("ws_materials{LAYOUT_FILE_SUFFIX}"));
        assert_eq!(active_layout_override_file(&world), None);
        std::fs::write(&ws, "x").unwrap();
        assert_eq!(active_layout_override_file(&world), Some(ws));
        show(&mut world, "user:Review", EditorMode::World);
        assert_eq!(active_layout_override_file(&world), None);
        let _ = std::fs::remove_dir_all(&config);
    }

    /// A per-mode override is written only for a dock edited after its baseline settled: what the
    /// feature profile does to a new dock, a tab a layout never saves and the shown tab are not
    /// edits; a closed panel is.
    #[test]
    fn an_override_follows_the_settled_baseline() {
        use crate::feature_profiles::{ActiveFeatureProfile, FeatureProfile};
        let config = dir("override-baseline");
        let mut app = regia_app::App::new();
        crate::agent_ext::install(app.world_mut());
        let world = app.world_mut();
        world.insert_resource(crate::editor_prefs::EditorConfigPaths::at(&config));
        crate::feature_profiles::sync(world);
        let no_rects = crate::editor_layout::WindowRects::new();
        let mut views = DockViews::default();
        let mut dock = crate::editor_layout::default_dock();
        views.sync_startup_mode(&mut dock, world);
        let file = mode_layout_path(&config, EditorMode::Terrain);
        let switch = |views: &mut DockViews, dock: &mut DockState<Panel>, world: &mut World, id: &str| {
            ViewRequests::push(world, ViewRequest::SetWorkspace(id.to_owned()));
            views.apply_requests(dock, world);
            // The frame the switch applies in: the profile pass, then the baseline settles.
            views.sync_profile(dock, world);
            views.settle_baseline(dock);
        };
        fn layout(dock: &DockState<Panel>) -> LayoutDoc {
            LayoutDoc::from_dock(dock)
        }

        // UI only, then Terrain: the profile removes the terrain panels from the new dock.
        world.insert_resource(ActiveFeatureProfile {
            profile: FeatureProfile::ui_only(),
            root: None,
            generation: 2,
        });
        switch(&mut views, &mut dock, world, "terrain");
        assert!(
            !layout(&dock).panel_ids().contains(&"terrain"),
            "the profile hid it"
        );
        switch(&mut views, &mut dock, world, LEVEL_WORKSPACE);
        assert!(!file.exists(), "an unedited dock wrote an override");

        // Back on Terrain: the shown tab and a transient game tab are not layout edits either.
        switch(&mut views, &mut dock, world, "terrain");
        assert!(!file.exists());
        let before = layout(&dock);
        let extras = crate::editor_layout::dock_extras_fingerprint(&dock);
        let _ = dock.set_active_tab(dock.find_tab(&Panel::Viewport).expect("tab"));
        dock.main_surface_mut()
            .push_to_focused_leaf(Panel::GameView(crate::pie_process::ProcessRole::Server));
        assert_ne!(
            crate::editor_layout::dock_extras_fingerprint(&dock),
            extras,
            "the tabs the dock shows changed"
        );
        assert_eq!(layout(&dock), before, "the saved layout did not");
        switch(&mut views, &mut dock, world, LEVEL_WORKSPACE);
        assert!(!file.exists(), "shown and unsaved tabs wrote an override");

        // A closed panel is an edit: the switch away writes it, with the panel gone.
        switch(&mut views, &mut dock, world, "terrain");
        let closed = [Panel::Outliner, Panel::Inspector, Panel::Viewport]
            .into_iter()
            .find(|panel| dock.find_tab(panel).is_some())
            .expect("a tab to close");
        assert!(views.hide_panel(&mut dock, &no_rects, closed));
        switch(&mut views, &mut dock, world, LEVEL_WORKSPACE);
        let saved = read_layout_override(&file).expect("the edit is saved");
        assert!(!saved.panel_ids().contains(&closed.id()));
        // Without a further edit nothing is written again.
        std::fs::remove_file(&file).unwrap();
        switch(&mut views, &mut dock, world, "terrain");
        switch(&mut views, &mut dock, world, LEVEL_WORKSPACE);
        assert!(!file.exists(), "no edit, no file");
        // Reset deletes the override the view owns.
        switch(&mut views, &mut dock, world, "terrain");
        std::fs::write(&file, "x").unwrap();
        views.clear_active_mode_layout(world);
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&config);
    }

    #[test]
    fn floating_observations_ignore_placement_and_clamping_but_save_moves() {
        let config = dir("observed-rectangles");
        let mut app = regia_app::App::new();
        crate::agent_ext::install(app.world_mut());
        let world = app.world_mut();
        world.insert_resource(crate::editor_prefs::EditorConfigPaths::at(&config));
        let mut views = DockViews::default();
        let mut dock = crate::editor_layout::default_dock();
        views
            .apply(&mut dock, world, ViewRequest::SetWorkspace("terrain".into()))
            .unwrap();
        let _ = dock.remove_tab(dock.find_tab(&Panel::Outliner).unwrap());
        let window = dock.add_window(vec![Panel::Outliner]);
        views.note_baseline(&dock);
        let mut rects = crate::editor_layout::WindowRects::new();
        rects.insert(window.0, (100.0, 100.0, 300.0, 200.0));
        views.observe_window_rects(&dock, &rects, [1280.0, 800.0], true);
        let file = mode_layout_path(&config, EditorMode::Terrain);
        views.save_mode_layout_on_exit(&dock, &rects, world);
        assert!(!file.exists(), "initial placement wrote an override");
        rects.insert(window.0, (50.0, 0.0, 300.0, 200.0));
        views.observe_window_rects(&dock, &rects, [1280.0, 800.0], true);
        views.save_mode_layout_on_exit(&dock, &rects, world);
        assert!(!file.exists(), "automatic clamping wrote an override");
        rects.insert(window.0, (40.0, 0.0, 300.0, 200.0));
        views.observe_window_rects(&dock, &rects, [1024.0, 768.0], false);
        views.save_mode_layout_on_exit(&dock, &rects, world);
        assert!(!file.exists(), "a screen resize wrote an override");
        rects.insert(window.0, (60.0, 10.0, 300.0, 200.0));
        views.observe_window_rects(&dock, &rects, [1024.0, 768.0], false);
        views.save_mode_layout_on_exit(&dock, &rects, world);
        let saved = read_layout_override(&file).unwrap();
        assert_eq!(saved.floating[0].rect, Some((60.0, 10.0, 300.0, 200.0)));
        views
            .apply_with_rects(
                &mut dock,
                &rects,
                world,
                ViewRequest::ToggleMaximize(Some(Panel::Outliner)),
            )
            .unwrap();
        views.save_mode_layout_on_exit(&dock, &crate::editor_layout::WindowRects::new(), world);
        assert_eq!(
            read_layout_override(&file).unwrap().floating[0].rect,
            saved.floating[0].rect
        );
        let _ = std::fs::remove_dir_all(config);
    }
}
