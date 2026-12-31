// SPDX-License-Identifier: MPL-2.0
//! Static-mesh attachment points in `.meta` settings (AST-20, ADR-13598, ADR-16599).
//!
//! Named mesh-space attachment points (`attach_points` in `.meta` v5) are edited from the Mesh
//! Asset Viewer and through `editor.mesh_attach_points`, stored in the mesh's `.meta` settings
//! while preserving every unrelated importer setting, undone one command per add/move/rename/remove,
//! and surfaced as attach targets in the Inspector for entities and components attaching to a mesh.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use glam::{EulerRot, Quat, Vec3};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset::{
    MAX_ATTACH_POINTS, MetaSidecar, StaticAttachPoint, static_attach_points, validate_attach_point_name,
    validate_attach_points, with_static_attach_points,
};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use regia_render::MeshSource;
use regia_scene::prelude::Transform;
use serde_json::{Value, json};

use crate::agent_ext::EditorProject;
use crate::asset_ops_agent::{IMPORT_SETTINGS_WRITES, assets_request_path, reasoned};
use crate::atomic_write::{CheckedSaveError, DiskBase, save_checked};
use crate::command::{
    CommandTouch, EditorCommand, SetProperty, SetTransform, StepFailure, UndoStack, apply_and_push,
};
use crate::viewport_agent::Handler;

/// File extensions treated as static-mesh sources for `.meta` `attach_points`.
const STATIC_MESH_EXTENSIONS: &[&str] = &[
    "gltf", "glb", "obj", "fbx", "ply", "stl", "usd", "usda", "usdc", "usdz",
];

/// Whether `path` names a static-mesh source format that carries `.meta` `attach_points`.
#[must_use]
pub fn is_static_mesh_path(path: &str) -> bool {
    if path.to_ascii_lowercase().starts_with("builtin:") {
        return false;
    }
    let Some((_, ext)) = path.rsplit_once('.') else {
        return false;
    };
    let lower = ext.to_ascii_lowercase();
    STATIC_MESH_EXTENSIONS.contains(&lower.as_str())
}

/// One undoable edit to a static mesh's `.meta` `attach_points`.
#[derive(Debug, Clone, PartialEq)]
pub enum AttachPointEdit {
    /// Add a new named attachment point in mesh space.
    Add {
        /// Unique name per mesh.
        name: String,
        /// Mesh-space position in meters.
        position: [f32; 3],
        /// Mesh-space unit quaternion `(x, y, z, w)`.
        rotation: [f32; 4],
    },
    /// Update position and/or rotation of an existing attachment point.
    Move {
        /// Existing attachment point name.
        name: String,
        /// New mesh-space position (`None` keeps existing position).
        position: Option<[f32; 3]>,
        /// New mesh-space unit quaternion (`None` keeps existing rotation).
        rotation: Option<[f32; 4]>,
    },
    /// Rename an existing attachment point while preserving its transform.
    Rename {
        /// Current attachment point name.
        name: String,
        /// Replacement unique name.
        new_name: String,
    },
    /// Remove an existing attachment point by name.
    Remove {
        /// Attachment point name to remove.
        name: String,
    },
}

/// Checked `.meta` rewrite ready to apply atomically and revert on undo.
#[derive(Debug, Clone)]
pub struct AttachPointsMetaPlan {
    /// Project-relative mesh source path (`assets/...`).
    pub rel: String,
    /// Absolute `.meta` sidecar path.
    pub meta_path: PathBuf,
    /// Exact `.meta` bytes before the edit (restored on undo).
    pub old_meta: Vec<u8>,
    /// Exact `.meta` bytes after the edit.
    pub new_meta: Vec<u8>,
    /// Canonical updated settings string (`None` when all settings keys are absent).
    pub settings: Option<String>,
    /// Resulting attachment point list.
    pub points: Vec<StaticAttachPoint>,
}

/// Result of an applied attach-point edit.
#[derive(Debug, Clone)]
pub struct AttachPointsOutcome {
    /// Project-relative mesh source path.
    pub path: String,
    /// Resulting attachment point list.
    pub attach_points: Vec<StaticAttachPoint>,
    /// Canonical `.meta` settings string after the edit.
    pub settings: Option<String>,
    /// Undo stack depth after pushing the command.
    pub undo_depth: usize,
}

/// One undo step rewriting a static mesh's `.meta` `attach_points` (ADR-13598, ADR-16599).
#[derive(Debug, Clone)]
pub struct SetMeshAttachPointsCommand {
    /// Project-relative mesh path.
    pub rel: String,
    /// Absolute `.meta` path on disk.
    pub meta_path: PathBuf,
    /// `.meta` bytes before the edit.
    pub old: Vec<u8>,
    /// `.meta` bytes after the edit.
    pub new: Vec<u8>,
    /// Human-readable undo entry label.
    pub label: String,
    /// What the running history step wrote and replaced, while it can still be put back.
    prepared: Option<PreparedMeta>,
}

/// One `.meta` write of a history step.
#[derive(Debug, Clone)]
struct PreparedMeta {
    replaced: Vec<u8>,
    written: DiskBase,
}

impl SetMeshAttachPointsCommand {
    /// Writes the `.meta` with the attachment points of `to` in place of those of `from`, and
    /// returns what it wrote (`None`: the points already are those of `to`).
    ///
    /// A file that still holds `from` becomes exactly `to`. One that was rewritten since (a cook
    /// or an importer setting) keeps everything but its attachment points.
    ///
    /// # Errors
    ///
    /// The file's attachment points are not those of `from`, or it cannot be read, parsed or
    /// written. It is left alone then.
    fn swap(&self, from: &[u8], to: &[u8]) -> Result<Option<PreparedMeta>, String> {
        let base = DiskBase::read(&self.meta_path)?;
        let Some(current) = base.bytes.clone() else {
            return Err(format!("{} no longer exists", self.meta_path.display()));
        };
        let next = if current == from {
            to.to_vec()
        } else {
            let points = |bytes: &[u8]| {
                let invalid = |e: String| format!("{}: {e}", self.meta_path.display());
                let meta = MetaSidecar::from_ron(bytes).map_err(|e| invalid(e.to_string()))?;
                let points = static_attach_points(meta.settings.as_deref()).map_err(invalid)?;
                Ok::<_, String>((meta, points))
            };
            let (mut meta, now) = points(&current)?;
            let (_, wanted) = points(to)?;
            if now == wanted {
                return Ok(None);
            }
            if now != points(from)?.1 {
                return Err(format!(
                    "the attachment points in {} changed on disk since the edit; nothing was written",
                    self.meta_path.display()
                ));
            }
            meta.settings = with_static_attach_points(meta.settings.as_deref(), &wanted)
                .map_err(|e| format!("{}: {e}", self.meta_path.display()))?;
            let text = meta.to_ron_string();
            text.map_err(|e| format!("cannot serialize {}: {e}", self.meta_path.display()))?
                .into_bytes()
        };
        let written = write_meta(&base, &next)?;
        Ok(Some(PreparedMeta {
            replaced: current,
            written,
        }))
    }

    /// The swap of a step run without its preparation; a failure is logged.
    fn swap_or_warn(&self, from: &[u8], to: &[u8]) {
        if let Err(err) = self.swap(from, to) {
            tracing::warn!(
                target: "regia_editor",
                path = %self.meta_path.display(),
                "mesh attach points write failed: {err}"
            );
        }
    }
}

/// Writes `bytes` over the `.meta` read as `base` when it still holds those bytes, and tells the
/// readers of import settings.
fn write_meta(base: &DiskBase, bytes: &[u8]) -> Result<DiskBase, String> {
    let saved = save_checked(&base.path, Some(base), Some(bytes), false).map_err(|e| match e {
        CheckedSaveError::Conflict { path } => {
            format!(
                "{} changed on disk while it was edited; nothing was written",
                path.display()
            )
        }
        other => other.to_string(),
    })?;
    IMPORT_SETTINGS_WRITES.fetch_add(1, Ordering::Relaxed);
    Ok(saved.base)
}

impl EditorCommand for SetMeshAttachPointsCommand {
    // The write can fail, so it runs in the preparation: a refused step leaves the history where
    // it is. The commands of one step are all prepared before the first runs, and each expects the
    // file as the one before it left it.
    fn prepare_apply(&mut self, _world: &mut World) -> Result<(), StepFailure> {
        self.prepared = self.swap(&self.old, &self.new).map_err(StepFailure::new)?;
        Ok(())
    }

    fn prepare_revert(&mut self, _world: &mut World) -> Result<(), StepFailure> {
        self.prepared = self.swap(&self.new, &self.old).map_err(StepFailure::new)?;
        Ok(())
    }

    fn unprepare(&mut self) {
        if let Some(prepared) = self.prepared.take()
            && let Err(err) = write_meta(&prepared.written, &prepared.replaced)
        {
            tracing::warn!(
                target: "regia_editor",
                path = %self.meta_path.display(),
                "mesh attach points could not be put back: {err}"
            );
        }
    }

    fn apply(&mut self, _world: &mut World) {
        if self.prepared.take().is_none() {
            self.swap_or_warn(&self.old, &self.new);
        }
    }

    fn revert(&mut self, _world: &mut World) {
        if self.prepared.take().is_none() {
            self.swap_or_warn(&self.new, &self.old);
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::asset(
            self.rel.clone(),
            Some("settings.attach_points".to_string()),
        )]
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (Vec::new(), vec![self.rel.clone()])
    }

    fn description(&self) -> String {
        self.label.clone()
    }
}

fn load_mesh_meta(root: &Path, path: &str) -> Result<(String, PathBuf, Vec<u8>, MetaSidecar), RpcError> {
    let full = assets_request_path(root, "path", path)?;
    let rel = crate::content::slash_path(full.strip_prefix(root).unwrap_or(&full));
    if !is_static_mesh_path(&rel) {
        return Err(reasoned(
            "attach_point_not_mesh",
            format!("{rel} is not a static mesh source (expected gltf, glb, obj, fbx, ply, stl or usd)"),
        ));
    }
    if !full.is_file() {
        return Err(RpcError::not_found(
            format!("{rel} does not exist or is not a file"),
            "editor.list_assets shows the project's files",
        ));
    }
    let meta_path = regia_asset::meta_path_for(&full);
    let bytes = std::fs::read(&meta_path).map_err(|_| {
        reasoned(
            "asset_not_imported",
            format!("{rel} has no .meta: import or cook it once before editing attachment points"),
        )
    })?;
    let meta = MetaSidecar::from_ron(&bytes).map_err(|e| {
        reasoned(
            "attach_point_meta_invalid",
            format!("{} does not parse: {e}", meta_path.display()),
        )
    })?;
    Ok((rel, meta_path, bytes, meta))
}

/// Reads the saved static attachment points of `path` from its `.meta` sidecar.
///
/// # Errors
///
/// `path_outside_project`, `attach_point_not_mesh`, `F0003` (missing file),
/// `asset_not_imported`, or `attach_point_meta_invalid`.
pub fn read_mesh_attach_points(
    root: &Path,
    path: &str,
) -> Result<(String, Vec<StaticAttachPoint>, Option<String>), RpcError> {
    let (rel, _, _, meta) = load_mesh_meta(root, path)?;
    let points = static_attach_points(meta.settings.as_deref())
        .map_err(|e| reasoned("attach_point_meta_invalid", format!("{rel}: {e}")))?;
    Ok((rel, points, meta.settings))
}

/// Plans an atomic `.meta` rewrite replacing `attach_points` with `points` while preserving
/// every unrelated importer setting.
///
/// # Errors
///
/// Validation errors (`attach_point_name_invalid`, `attach_point_duplicate`,
/// `attach_point_transform_invalid`, `attach_point_limit`), `attach_point_meta_invalid`,
/// `attach_point_not_mesh`, `asset_not_imported`, `path_outside_project`, or `F0003`.
pub fn plan_mesh_attach_points(
    root: &Path,
    path: &str,
    points: &[StaticAttachPoint],
) -> Result<AttachPointsMetaPlan, RpcError> {
    validate_points_rpc(points)?;
    let (rel, meta_path, old_meta, mut meta) = load_mesh_meta(root, path)?;
    let settings = with_static_attach_points(meta.settings.as_deref(), points)
        .map_err(|e| reasoned("attach_point_meta_invalid", format!("{rel}: {e}")))?;
    meta.settings = settings.clone();
    let encoded = meta.to_ron_string().map_err(|e| {
        reasoned(
            "attach_point_io",
            format!("cannot serialize {}: {e}", meta_path.display()),
        )
    })?;
    Ok(AttachPointsMetaPlan {
        rel,
        meta_path,
        old_meta,
        new_meta: encoded.into_bytes(),
        settings,
        points: points.to_vec(),
    })
}

fn validate_name_rpc(name: &str) -> Result<(), RpcError> {
    validate_attach_point_name(name).map_err(|e| reasoned("attach_point_name_invalid", e))
}

fn validate_transform_rpc(name: &str, position: [f32; 3], rotation: [f32; 4]) -> Result<(), RpcError> {
    let probe = StaticAttachPoint::new(name, position, rotation);
    if !probe.position.iter().all(|v| v.is_finite()) {
        return Err(reasoned(
            "attach_point_transform_invalid",
            format!("attach point {name:?}: position must have finite coordinates"),
        ));
    }
    if !probe.rotation.iter().all(|v| v.is_finite()) {
        return Err(reasoned(
            "attach_point_transform_invalid",
            format!("attach point {name:?}: rotation must have finite quaternion components"),
        ));
    }
    let len_sq: f32 = probe.rotation.iter().map(|v| v * v).sum();
    if !len_sq.is_finite() || len_sq <= 1.0e-12 || (len_sq - 1.0).abs() > 1.0e-2 {
        return Err(reasoned(
            "attach_point_transform_invalid",
            format!("attach point {name:?}: rotation must be a unit quaternion (got norm^2 = {len_sq})"),
        ));
    }
    Ok(())
}

fn validate_points_rpc(points: &[StaticAttachPoint]) -> Result<(), RpcError> {
    if points.len() > MAX_ATTACH_POINTS {
        return Err(reasoned(
            "attach_point_limit",
            format!("attach_points exceeds {MAX_ATTACH_POINTS} entries"),
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for point in points {
        validate_name_rpc(&point.name)?;
        validate_transform_rpc(&point.name, point.position, point.rotation)?;
        if !seen.insert(point.name.as_str()) {
            return Err(reasoned(
                "attach_point_duplicate",
                format!("duplicate attach point name {:?}", point.name),
            ));
        }
    }
    validate_attach_points(points).map_err(|e| reasoned("attach_point_meta_invalid", e))
}

/// Applies one attach-point edit (`add`, `move`, `rename`, or `remove`) to `path`'s `.meta`,
/// pushing one undo command onto [`UndoStack`].
///
/// # Errors
///
/// Refuses invalid names, duplicate names, missing points, non-finite/non-unit transforms,
/// non-mesh paths, missing `.meta` files, unparseable `.meta` settings, or a `.meta` that cannot be
/// written (`attach_point_io`) without modifying disk state or the undo stack.
pub fn apply_attach_point_edit(
    world: &mut World,
    root: &Path,
    path: &str,
    edit: AttachPointEdit,
) -> Result<AttachPointsOutcome, RpcError> {
    let (rel, mut points, _) = read_mesh_attach_points(root, path)?;
    let label = match edit {
        AttachPointEdit::Add {
            name,
            position,
            rotation,
        } => {
            validate_name_rpc(&name)?;
            validate_transform_rpc(&name, position, rotation)?;
            if points.len() >= MAX_ATTACH_POINTS {
                return Err(reasoned(
                    "attach_point_limit",
                    format!("{rel} already has {MAX_ATTACH_POINTS} attachment points"),
                ));
            }
            if points.iter().any(|p| p.name == name) {
                return Err(reasoned(
                    "attach_point_duplicate",
                    format!("{rel} already has an attachment point named {name:?}"),
                ));
            }
            let normalized = StaticAttachPoint::new(name.clone(), position, rotation)
                .normalized()
                .map_err(|e| reasoned("attach_point_transform_invalid", e))?;
            points.push(normalized);
            format!("Add attach point {name} on {rel}")
        }
        AttachPointEdit::Move {
            name,
            position,
            rotation,
        } => {
            let slot = points.iter_mut().find(|p| p.name == name).ok_or_else(|| {
                reasoned(
                    "attach_point_not_found",
                    format!("{rel} has no attachment point named {name:?}"),
                )
            })?;
            let next_pos = position.unwrap_or(slot.position);
            let next_rot = rotation.unwrap_or(slot.rotation);
            validate_transform_rpc(&name, next_pos, next_rot)?;
            let normalized = StaticAttachPoint::new(name.clone(), next_pos, next_rot)
                .normalized()
                .map_err(|e| reasoned("attach_point_transform_invalid", e))?;
            *slot = normalized;
            format!("Move attach point {name} on {rel}")
        }
        AttachPointEdit::Rename { name, new_name } => {
            validate_name_rpc(&new_name)?;
            let Some(index) = points.iter().position(|p| p.name == name) else {
                return Err(reasoned(
                    "attach_point_not_found",
                    format!("{rel} has no attachment point named {name:?}"),
                ));
            };
            if name != new_name && points.iter().any(|p| p.name == new_name) {
                return Err(reasoned(
                    "attach_point_duplicate",
                    format!("{rel} already has an attachment point named {new_name:?}"),
                ));
            }
            points[index].name = new_name.clone();
            format!("Rename attach point {name} to {new_name} on {rel}")
        }
        AttachPointEdit::Remove { name } => {
            let Some(index) = points.iter().position(|p| p.name == name) else {
                return Err(reasoned(
                    "attach_point_not_found",
                    format!("{rel} has no attachment point named {name:?}"),
                ));
            };
            points.remove(index);
            format!("Remove attach point {name} on {rel}")
        }
    };

    let plan = plan_mesh_attach_points(root, &rel, &points)?;
    let command = SetMeshAttachPointsCommand {
        rel: plan.rel.clone(),
        meta_path: plan.meta_path,
        old: plan.old_meta,
        new: plan.new_meta,
        label,
        prepared: None,
    };
    let base = DiskBase::new(&command.meta_path, command.old.clone());
    write_meta(&base, &command.new).map_err(|e| reasoned("attach_point_io", e))?;
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
    let undo_depth = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
    Ok(AttachPointsOutcome {
        path: plan.rel,
        attach_points: plan.points,
        settings: plan.settings,
        undo_depth,
    })
}

// ---------------------------------------------------------------------------
// Mesh Asset Viewer UI state and section
// ---------------------------------------------------------------------------

/// Asset Viewer UI state for editing a static mesh's `.meta` attachment points.
#[derive(Debug, Default)]
pub struct AttachPointsUiState {
    loaded_path: Option<String>,
    meta_writes: u64,
    /// Cached attachment points for the open mesh.
    pub points: Vec<StaticAttachPoint>,
    /// Text buffer for adding a new point.
    pub new_name: String,
    /// Rename text buffers keyed by current point name.
    pub rename_buffers: BTreeMap<String, String>,
    /// Last refusal message shown in the viewer.
    pub error: Option<String>,
    /// Edit queued by a widget this frame, executed by [`run_pending_viewer_edit`].
    pub pending: Option<AttachPointEdit>,
}

impl AttachPointsUiState {
    /// Clears cached viewer state when another asset opens.
    pub fn reset(&mut self) {
        self.loaded_path = None;
        self.points.clear();
        self.new_name.clear();
        self.rename_buffers.clear();
        self.error = None;
        self.pending = None;
    }

    fn refresh_if_stale(&mut self, root: &Path, path: &str) {
        let writes = IMPORT_SETTINGS_WRITES.load(Ordering::Relaxed);
        if self.loaded_path.as_deref() == Some(path) && self.meta_writes == writes {
            return;
        }
        self.loaded_path = Some(path.to_string());
        self.meta_writes = writes;
        match read_mesh_attach_points(root, path) {
            Ok((_, points, _)) => {
                self.points = points;
                self.rename_buffers
                    .retain(|name, _| self.points.iter().any(|p| p.name == *name));
                for p in &self.points {
                    self.rename_buffers
                        .entry(p.name.clone())
                        .or_insert_with(|| p.name.clone());
                }
            }
            Err(_) => {
                self.points.clear();
                self.rename_buffers.clear();
            }
        }
    }
}

fn next_default_name(points: &[StaticAttachPoint]) -> String {
    (1usize..)
        .map(|i| format!("attach_{i}"))
        .find(|candidate| !points.iter().any(|p| p.name == *candidate))
        .unwrap_or_else(|| "attach_1".to_string())
}

/// Draws the collapsible **Attachment points** editor inside the Mesh Asset Viewer.
pub fn mesh_viewer_section(
    ui: &mut egui::Ui,
    state: &mut AttachPointsUiState,
    root: Option<&Path>,
    path: &str,
) {
    let Some(root) = root else {
        return;
    };
    if !is_static_mesh_path(path) {
        return;
    }
    state.refresh_if_stale(root, path);
    let title = tr!(
        "ed-mesh-attach-points-title",
        "Attachment points ({ $count })",
        count = state.points.len()
    );
    egui::CollapsingHeader::new(title)
        .id_salt(("asset-viewer-attach-points", path))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    crate::controls::floor_singleline(ui, &mut state.new_name)
                        .hint_text("attach_1") // l10n: verbatim
                        .desired_width(140.0),
                );
                if crate::agent_parity::action_button(ui, &crate::agent_parity::VIEWER_ATTACH_ADD).clicked() {
                    let chosen = state.new_name.trim();
                    let name = if chosen.is_empty() {
                        next_default_name(&state.points)
                    } else {
                        chosen.to_string()
                    };
                    state.new_name.clear();
                    state.pending = Some(AttachPointEdit::Add {
                        name,
                        position: [0.0, 0.0, 0.0],
                        rotation: regia_asset::default_attach_point_rotation(),
                    });
                }
            });
            if let Some(err) = &state.error {
                let color = crate::theme::tone(
                    ui.ctx(),
                    crate::theme::Tone::Error,
                    egui::Color32::from_rgb(255, 120, 100),
                );
                ui.colored_label(
                    color,
                    crate::controls::status_line(crate::theme::Tone::Error, err),
                );
            }
            let points_snapshot = state.points.clone();
            for point in &points_snapshot {
                ui.separator();
                ui.horizontal(|ui| {
                    let buf = state
                        .rename_buffers
                        .entry(point.name.clone())
                        .or_insert_with(|| point.name.clone());
                    ui.add(crate::controls::floor_singleline(ui, buf).desired_width(120.0));
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::VIEWER_ATTACH_RENAME)
                        .clicked()
                    {
                        let new_name = buf.trim().to_string();
                        if new_name != point.name {
                            state.pending = Some(AttachPointEdit::Rename {
                                name: point.name.clone(),
                                new_name,
                            });
                        }
                    }
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::VIEWER_ATTACH_REMOVE)
                        .clicked()
                    {
                        state.pending = Some(AttachPointEdit::Remove {
                            name: point.name.clone(),
                        });
                    }
                });
                let mut pos = point.position;
                let mut pos_changed = false;
                ui.horizontal(|ui| {
                    ui.label(tr!("ed-mesh-attach-points-position", "Position"));
                    for axis in &mut pos {
                        pos_changed |= ui.add(egui::DragValue::new(axis).speed(0.01)).changed();
                    }
                });
                let q = Quat::from_xyzw(
                    point.rotation[0],
                    point.rotation[1],
                    point.rotation[2],
                    point.rotation[3],
                )
                .normalize();
                let (rx, ry, rz) = q.to_euler(EulerRot::XYZ);
                let mut deg = [rx.to_degrees(), ry.to_degrees(), rz.to_degrees()];
                let mut rot_changed = false;
                ui.horizontal(|ui| {
                    ui.label(tr!("ed-mesh-attach-points-rotation", "Rotation°"));
                    for axis in &mut deg {
                        rot_changed |= ui.add(egui::DragValue::new(axis).speed(0.5)).changed();
                    }
                });
                if pos_changed || rot_changed {
                    let next_rot = if rot_changed {
                        let nq = Quat::from_euler(
                            EulerRot::XYZ,
                            deg[0].to_radians(),
                            deg[1].to_radians(),
                            deg[2].to_radians(),
                        )
                        .normalize();
                        Some(nq.to_array())
                    } else {
                        None
                    };
                    state.pending = Some(AttachPointEdit::Move {
                        name: point.name.clone(),
                        position: pos_changed.then_some(pos),
                        rotation: next_rot,
                    });
                }
            }
        });
}

/// Executes any attach-point edit queued by [`mesh_viewer_section`] through the undo stack.
pub fn run_pending_viewer_edit(state: &mut AttachPointsUiState, path: Option<&str>, world: &mut World) {
    let Some(edit) = state.pending.take() else {
        return;
    };
    let Some(path) = path else {
        state.error = Some("no mesh is open".to_string());
        return;
    };
    let Some(root) = world
        .get_resource::<EditorProject>()
        .and_then(|project| project.root.clone())
    else {
        state.error = Some("no project is open".to_string());
        return;
    };
    match apply_attach_point_edit(world, &root, path, edit) {
        Ok(outcome) => {
            state.points = outcome.attach_points;
            state.meta_writes = IMPORT_SETTINGS_WRITES.load(Ordering::Relaxed);
            state.loaded_path = Some(outcome.path);
            state.rename_buffers.clear();
            for p in &state.points {
                state.rename_buffers.insert(p.name.clone(), p.name.clone());
            }
            state.error = None;
        }
        Err(err) => {
            state.error = Some(err.message);
        }
    }
}

// ---------------------------------------------------------------------------
// Inspector attach-target integration
// ---------------------------------------------------------------------------

/// Where an entity's available static-mesh attach targets came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachTargetSource {
    /// From the parent entity's [`MeshSource`].
    Parent,
    /// From the entity's own [`MeshSource`].
    SelfMesh,
    /// No parent or self static mesh carries attach points.
    None,
}

impl AttachTargetSource {
    /// Lowercase wire name (`parent`, `self`, `none`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parent => "parent",
            Self::SelfMesh => "self",
            Self::None => "none",
        }
    }
}

/// Static-mesh attach targets resolved for an inspected entity.
#[derive(Debug, Clone, PartialEq)]
pub struct EntityAttachTargets {
    /// Project-relative mesh path supplying the targets (`None` when unavailable).
    pub mesh_path: Option<String>,
    /// Whether the targets come from the parent mesh or the entity itself.
    pub source: AttachTargetSource,
    /// Saved static-mesh attachment points.
    pub targets: Vec<StaticAttachPoint>,
}

/// Resolves the static-mesh attachment points available as attach targets for `entity` in the
/// Inspector: prefers the parent entity's [`MeshSource`], falling back to `entity`'s own
/// [`MeshSource`].
#[must_use]
pub fn attach_targets_for_entity(world: &World, entity: Entity) -> EntityAttachTargets {
    let Some(root) = world
        .get_resource::<EditorProject>()
        .and_then(|project| project.root.as_deref())
    else {
        return EntityAttachTargets {
            mesh_path: None,
            source: AttachTargetSource::None,
            targets: Vec::new(),
        };
    };
    let read_from = |candidate: Entity| -> Option<(String, Vec<StaticAttachPoint>)> {
        let mesh = world.get::<MeshSource>(candidate)?;
        if !is_static_mesh_path(&mesh.mesh) {
            return None;
        }
        let (rel, points, _) = read_mesh_attach_points(root, &mesh.mesh).ok()?;
        Some((rel, points))
    };
    if let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent)
        && let Some((rel, points)) = read_from(parent)
        && !points.is_empty()
    {
        return EntityAttachTargets {
            mesh_path: Some(rel),
            source: AttachTargetSource::Parent,
            targets: points,
        };
    }
    if let Some((rel, points)) = read_from(entity)
        && !points.is_empty()
    {
        return EntityAttachTargets {
            mesh_path: Some(rel),
            source: AttachTargetSource::SelfMesh,
            targets: points,
        };
    }
    EntityAttachTargets {
        mesh_path: None,
        source: AttachTargetSource::None,
        targets: Vec::new(),
    }
}

/// Snaps `entity`'s local [`Transform`] to the named static-mesh attach point in one undo step
/// ([`SetTransform`]), keeping its existing scale.
///
/// # Errors
///
/// Missing entity (`F0003`), missing project, missing mesh/target (`attach_point_not_found`), or
/// meta read/validation errors.
pub fn attach_entity_to_target(
    world: &mut World,
    entity: Entity,
    mesh_path: Option<&str>,
    target_name: &str,
) -> Result<StaticAttachPoint, RpcError> {
    if world.get_entity(entity).is_err() {
        return Err(RpcError::not_found(
            format!("entity {} does not exist", entity.to_bits()),
            "pass a live entity id",
        ));
    }
    let targets = match mesh_path {
        Some(path) => {
            let root = world
                .get_resource::<EditorProject>()
                .and_then(|project| project.root.clone())
                .ok_or_else(|| reasoned("attach_point_no_project", "no project is open"))?;
            let (_, points, _) = read_mesh_attach_points(&root, path)?;
            points
        }
        None => attach_targets_for_entity(world, entity).targets,
    };
    let point = targets
        .into_iter()
        .find(|p| p.name == target_name)
        .ok_or_else(|| {
            reasoned(
                "attach_point_not_found",
                format!("no attach target named {target_name:?} on the target mesh"),
            )
        })?;
    let current = world.get::<Transform>(entity).copied().unwrap_or_default();
    let next = Transform {
        translation: Vec3::from_array(point.position),
        rotation: Quat::from_xyzw(
            point.rotation[0],
            point.rotation[1],
            point.rotation[2],
            point.rotation[3],
        )
        .normalize(),
        scale: current.scale,
    };
    let cmd = SetTransform::capture(world, entity, next);
    apply_and_push(world, cmd);
    Ok(point)
}

/// Inspector section drawn under [`MeshSource`]: lists saved static-mesh attach points from the
/// mesh's `.meta` when non-empty.
pub fn mesh_source_inspector_section(ui: &mut egui::Ui, world: &World, entity: Entity) {
    let Some(root) = world
        .get_resource::<EditorProject>()
        .and_then(|project| project.root.as_deref())
    else {
        return;
    };
    let Some(mesh) = world.get::<MeshSource>(entity) else {
        return;
    };
    if !is_static_mesh_path(&mesh.mesh) {
        return;
    }
    let Ok((_, points, _)) = read_mesh_attach_points(root, &mesh.mesh) else {
        return;
    };
    if points.is_empty() {
        return;
    }
    ui.separator();
    ui.strong(tr!(
        "ed-mesh-attach-points-targets",
        "Attach targets ({ $count })",
        count = points.len()
    ));
    for point in &points {
        ui.weak(format!(
            "{} · ({:.2}, {:.2}, {:.2})",
            point.name, point.position[0], point.position[1], point.position[2]
        ));
    }
}

/// Inspector section drawn under [`Transform`] for a child entity whose parent has a static
/// [`MeshSource`] with saved `.meta` attach points: picking an attach target snaps the child's
/// local transform to that point in one undo step.
pub fn attach_target_inspector_section(ui: &mut egui::Ui, world: &mut World, entity: Entity) {
    let resolved = attach_targets_for_entity(world, entity);
    if resolved.source != AttachTargetSource::Parent || resolved.targets.is_empty() {
        return;
    }
    let mut picked: Option<String> = None;
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(tr!("ed-mesh-attach-points-target", "Attach target"));
        egui::ComboBox::from_id_salt(("inspector-attach-target", entity.to_bits()))
            .selected_text(tr!("ed-mesh-attach-points-snap", "Snap to attach point…"))
            .show_ui(ui, |ui| {
                for target in &resolved.targets {
                    if ui.selectable_label(false, &target.name).clicked() {
                        picked = Some(target.name.clone());
                    }
                }
            });
    });
    if let Some(name) = picked {
        let _ = attach_entity_to_target(world, entity, None, &name);
    }
}

/// Field names recognized on reflected components that attach to a static mesh point.
const ATTACH_TARGET_FIELD_NAMES: &[&str] = &["attach_point", "attach_target", "socket"];

/// Inspector section drawn under any reflected component with a `String` field named
/// `attach_point`, `attach_target`, or `socket` when the entity (or its parent) references a
/// static mesh with saved `.meta` attach points: picking a target updates that field through the
/// undo stack.
pub fn component_attach_target_inspector_section(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    component_type_path: &str,
) {
    let resolved = attach_targets_for_entity(world, entity);
    if resolved.targets.is_empty() {
        return;
    }
    let field_and_current: Option<(&'static str, String)> = {
        let Some(registry) = world.get_resource::<regia_ecs::reflect::AppTypeRegistry>() else {
            return;
        };
        let guard = registry.read();
        let Some(reg) = guard.get_with_type_path(component_type_path) else {
            return;
        };
        let Some(reflect_comp) = reg.data::<regia_ecs::reflect::ReflectComponent>() else {
            return;
        };
        let Ok(entity_ref) = world.get_entity(entity) else {
            return;
        };
        let Some(comp) = reflect_comp.reflect(entity_ref) else {
            return;
        };
        let regia_ecs::reflect::ReflectRef::Struct(s) = comp.reflect_ref() else {
            return;
        };
        ATTACH_TARGET_FIELD_NAMES.iter().find_map(|&field| {
            let value = s.field(field)?.try_downcast_ref::<String>()?;
            Some((field, value.clone()))
        })
    };
    let Some((field_name, current)) = field_and_current else {
        return;
    };
    let mut picked: Option<String> = None;
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(tr!(
            "ed-mesh-attach-points-component-target",
            "Mesh attach target"
        ));
        let label = if current.is_empty() {
            tr!("ed-mesh-attach-points-pick", "Pick attach point…")
        } else {
            current.clone()
        };
        egui::ComboBox::from_id_salt((
            "inspector-component-attach-target",
            entity.to_bits(),
            component_type_path,
        ))
        .selected_text(label)
        .show_ui(ui, |ui| {
            for target in &resolved.targets {
                if ui
                    .selectable_label(current == target.name, &target.name)
                    .clicked()
                {
                    picked = Some(target.name.clone());
                }
            }
        });
    });
    if let Some(name) = picked
        && let Ok(cmd) = SetProperty::capture(world, entity, component_type_path, field_name, Box::new(name))
    {
        apply_and_push(world, cmd);
    }
}

// ---------------------------------------------------------------------------
// Agent protocol: editor.mesh_attach_points
// ---------------------------------------------------------------------------

fn parse_vec3(value: &Value, field: &str) -> Result<[f32; 3], RpcError> {
    let arr = value.as_array().filter(|a| a.len() == 3).ok_or_else(|| {
        reasoned(
            "attach_point_transform_invalid",
            format!("`{field}` must be [x, y, z]"),
        )
    })?;
    let mut out = [0.0f32; 3];
    for (i, item) in arr.iter().enumerate() {
        let Some(v) = item.as_f64() else {
            return Err(reasoned(
                "attach_point_transform_invalid",
                format!("`{field}[{i}]` must be a finite number"),
            ));
        };
        let f = v as f32;
        if !f.is_finite() {
            return Err(reasoned(
                "attach_point_transform_invalid",
                format!("`{field}[{i}]` must be a finite number"),
            ));
        }
        out[i] = f;
    }
    Ok(out)
}

fn parse_quat(value: &Value, field: &str) -> Result<[f32; 4], RpcError> {
    let arr = value.as_array().filter(|a| a.len() == 4).ok_or_else(|| {
        reasoned(
            "attach_point_transform_invalid",
            format!("`{field}` must be [x, y, z, w]"),
        )
    })?;
    let mut out = [0.0f32; 4];
    for (i, item) in arr.iter().enumerate() {
        let Some(v) = item.as_f64() else {
            return Err(reasoned(
                "attach_point_transform_invalid",
                format!("`{field}[{i}]` must be a finite number"),
            ));
        };
        let f = v as f32;
        if !f.is_finite() {
            return Err(reasoned(
                "attach_point_transform_invalid",
                format!("`{field}[{i}]` must be a finite number"),
            ));
        }
        out[i] = f;
    }
    Ok(out)
}

fn points_json(points: &[StaticAttachPoint]) -> Vec<Value> {
    points
        .iter()
        .map(|p| {
            json!({
                "name": p.name,
                "position": p.position,
                "rotation": p.rotation,
            })
        })
        .collect()
}

fn editor_mesh_attach_points(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = params.get("action").and_then(Value::as_str).unwrap_or("list");
    match action {
        "targets" => {
            let bits = params.get("entity").and_then(Value::as_u64).ok_or_else(|| {
                RpcError::invalid_params("`entity` (u64 bits) is required for action \"targets\"")
            })?;
            let entity = crate::command::entity_from_bits(bits)
                .filter(|e| world.get_entity(*e).is_ok())
                .ok_or_else(|| {
                    RpcError::not_found(format!("entity {bits} does not exist"), "pass a live entity id")
                })?;
            let resolved = attach_targets_for_entity(world, entity);
            Ok(json!({
                "entity": bits,
                "mesh_path": resolved.mesh_path,
                "source": resolved.source.as_str(),
                "targets": points_json(&resolved.targets),
            }))
        }
        "attach" => {
            let bits = params.get("entity").and_then(Value::as_u64).ok_or_else(|| {
                RpcError::invalid_params("`entity` (u64 bits) is required for action \"attach\"")
            })?;
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_params("`name` is required for action \"attach\""))?;
            let entity = crate::command::entity_from_bits(bits)
                .filter(|e| world.get_entity(*e).is_ok())
                .ok_or_else(|| {
                    RpcError::not_found(format!("entity {bits} does not exist"), "pass a live entity id")
                })?;
            let mesh_path = params.get("path").and_then(Value::as_str);
            let point = attach_entity_to_target(world, entity, mesh_path, name)?;
            let undo_depth = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
            Ok(json!({
                "entity": bits,
                "name": point.name,
                "position": point.position,
                "rotation": point.rotation,
                "undo_depth": undo_depth,
            }))
        }
        "list" | "add" | "move" | "rename" | "remove" => {
            let root = world
                .get_resource::<EditorProject>()
                .and_then(|project| project.root.clone())
                .ok_or_else(|| reasoned("attach_point_no_project", "no project is open"))?;
            let path = params
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .ok_or_else(|| {
                    RpcError::invalid_params("`path` (project-relative mesh under assets/) is required")
                })?;
            if action == "list" {
                let (rel, points, settings) = read_mesh_attach_points(&root, path)?;
                return Ok(json!({
                    "path": rel,
                    "attach_points": points_json(&points),
                    "settings": settings,
                }));
            }
            let edit =
                match action {
                    "add" => {
                        let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
                            RpcError::invalid_params("`name` is required for action \"add\"")
                        })?;
                        let position = match params.get("position") {
                            None | Some(Value::Null) => [0.0, 0.0, 0.0],
                            Some(v) => parse_vec3(v, "position")?,
                        };
                        let rotation = match params.get("rotation") {
                            None | Some(Value::Null) => regia_asset::default_attach_point_rotation(),
                            Some(v) => parse_quat(v, "rotation")?,
                        };
                        AttachPointEdit::Add {
                            name: name.to_string(),
                            position,
                            rotation,
                        }
                    }
                    "move" => {
                        let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
                            RpcError::invalid_params("`name` is required for action \"move\"")
                        })?;
                        let position = match params.get("position") {
                            None | Some(Value::Null) => None,
                            Some(v) => Some(parse_vec3(v, "position")?),
                        };
                        let rotation = match params.get("rotation") {
                            None | Some(Value::Null) => None,
                            Some(v) => Some(parse_quat(v, "rotation")?),
                        };
                        if position.is_none() && rotation.is_none() {
                            return Err(RpcError::invalid_params(
                                "action \"move\" requires `position` and/or `rotation`",
                            ));
                        }
                        AttachPointEdit::Move {
                            name: name.to_string(),
                            position,
                            rotation,
                        }
                    }
                    "rename" => {
                        let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
                            RpcError::invalid_params("`name` is required for action \"rename\"")
                        })?;
                        let new_name = params.get("new_name").and_then(Value::as_str).ok_or_else(|| {
                            RpcError::invalid_params("`new_name` is required for action \"rename\"")
                        })?;
                        AttachPointEdit::Rename {
                            name: name.to_string(),
                            new_name: new_name.to_string(),
                        }
                    }
                    _ => {
                        let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
                            RpcError::invalid_params("`name` is required for action \"remove\"")
                        })?;
                        AttachPointEdit::Remove {
                            name: name.to_string(),
                        }
                    }
                };
            let outcome = apply_attach_point_edit(world, &root, path, edit)?;
            Ok(json!({
                "path": outcome.path,
                "attach_points": points_json(&outcome.attach_points),
                "settings": outcome.settings,
                "undo_depth": outcome.undo_depth,
            }))
        }
        other => Err(reasoned(
            "attach_point_action_unknown",
            format!("unknown action {other:?} (list, add, move, rename, remove, targets, attach)"),
        )),
    }
}

/// Agent methods for static-mesh attachment points (`editor.mesh_attach_points`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.mesh_attach_points",
            tool: "mesh_attach_points",
            description: "Lists and edits named mesh-space attachment points (`attach_points` in `.meta` v5) on static \
                meshes, preserving every unrelated import setting, with one undo step per add, move, rename or remove. \
                Also queries inspector attach targets for an entity (`targets`) and snaps an entity to a target \
                (`attach`). Refusals: path_outside_project, asset_not_imported, attach_point_not_mesh, \
                attach_point_action_unknown, attach_point_name_invalid, attach_point_duplicate, \
                attach_point_not_found, attach_point_transform_invalid, attach_point_limit, \
                attach_point_meta_invalid, attach_point_no_project, attach_point_io.",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: false,
                    description: "list (default), add, move, rename, remove, targets, or attach.",
                },
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: false,
                    description: "Project-relative mesh path under assets/ (required for list, add, move, rename, remove; optional override for attach).",
                },
                ParamSchema {
                    name: "name",
                    kind: "string",
                    required: false,
                    description: "Attachment point name (for add, move, rename, remove, attach).",
                },
                ParamSchema {
                    name: "new_name",
                    kind: "string",
                    required: false,
                    description: "Replacement unique name (for rename).",
                },
                ParamSchema {
                    name: "position",
                    kind: "array",
                    required: false,
                    description: "Mesh-space position [x, y, z] in meters (for add/move).",
                },
                ParamSchema {
                    name: "rotation",
                    kind: "array",
                    required: false,
                    description: "Mesh-space unit quaternion [x, y, z, w] (for add/move).",
                },
                ParamSchema {
                    name: "entity",
                    kind: "integer",
                    required: false,
                    description: "Entity bits (for targets and attach).",
                },
            ],
            result: "list: { path, attach_points, settings }; add/move/rename/remove: { path, attach_points, settings, undo_depth }; targets: { entity, mesh_path, source, targets }; attach: { entity, name, position, rotation, undo_depth }",
            mutating: true,
            permission: Permission::Assets,
        },
        editor_mesh_attach_points as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_asset::{AssetId, MetaSidecar, meta_path_for};

    fn test_world(label: &str) -> (World, PathBuf, String) {
        let root = regia_test_utils::unique_temp_dir(label);
        let assets = root.join("assets");
        std::fs::create_dir_all(&assets).expect("assets");
        let glb_path = assets.join("turret.glb");
        std::fs::write(&glb_path, regia_asset_pipeline::fuzz_entry::glb_fixture()).expect("write glb");
        let mut meta = MetaSidecar::new("gltf", AssetId::new_random());
        meta.settings = Some("(forward: Keep, scale: 1.25, meshlets: true)".to_string());
        std::fs::write(
            meta_path_for(&glb_path),
            meta.to_ron_string().expect("encode meta"),
        )
        .expect("write meta");
        let mut world = World::new();
        world.insert_resource(EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(UndoStack::default());
        (world, root, "assets/turret.glb".to_string())
    }

    fn reason_of(result: Result<Value, RpcError>) -> String {
        match result {
            Ok(v) => panic!("expected error, got {v}"),
            Err(err) => err
                .data
                .as_ref()
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    fn call_method(world: &mut World, params: Value) -> Result<Value, RpcError> {
        let (_, handler) = methods()
            .into_iter()
            .find(|(schema, _)| schema.name == "editor.mesh_attach_points")
            .expect("editor.mesh_attach_points registered");
        handler(world, &params)
    }

    #[test]
    fn kib_static_attachment_import_agent_crud_undo_and_unrelated_settings() {
        let (mut world, root, rel) = test_world("kib-attach-crud");
        let meta_file = meta_path_for(&root.join(&rel));

        // 1. Add
        let added = call_method(
            &mut world,
            json!({
                "action": "add",
                "path": &rel,
                "name": "muzzle",
                "position": [0.0, 1.5, -2.0],
                "rotation": [0.0, 0.0, 0.0, 1.0],
            }),
        )
        .expect("add");
        assert_eq!(added["undo_depth"], 1);
        assert_eq!(added["attach_points"].as_array().map(Vec::len), Some(1));
        let settings = added["settings"].as_str().expect("settings");
        assert!(settings.contains("forward: Keep"));
        assert!(settings.contains("scale: 1.25"));
        assert!(settings.contains("meshlets: true"));

        // 2. Move
        let moved = editor_mesh_attach_points(
            &mut world,
            &json!({
                "action": "move",
                "path": &rel,
                "name": "muzzle",
                "position": [0.25, 1.75, -2.5],
                "rotation": [0.0, 0.707_106_77, 0.0, 0.707_106_77],
            }),
        )
        .expect("move");
        assert_eq!(moved["undo_depth"], 2);

        // 3. Rename
        let renamed = editor_mesh_attach_points(
            &mut world,
            &json!({
                "action": "rename",
                "path": &rel,
                "name": "muzzle",
                "new_name": "barrel_tip",
            }),
        )
        .expect("rename");
        assert_eq!(renamed["undo_depth"], 3);
        assert_eq!(renamed["attach_points"][0]["name"], "barrel_tip");

        // 4. Remove
        let removed = editor_mesh_attach_points(
            &mut world,
            &json!({
                "action": "remove",
                "path": &rel,
                "name": "barrel_tip",
            }),
        )
        .expect("remove");
        assert_eq!(removed["undo_depth"], 4);
        assert_eq!(removed["attach_points"].as_array().map(Vec::len), Some(0));
        let cleared_settings = removed["settings"].as_str().expect("unrelated kept");
        assert_eq!(cleared_settings, "(forward: Keep, scale: 1.25, meshlets: true)");

        // Undo remove -> barrel_tip is back on disk.
        assert!(crate::command::undo_world(&mut world));
        let (_, pts, _) = read_mesh_attach_points(&root, &rel).expect("read after undo remove");
        assert_eq!(pts.len(), 1);
        assert_eq!(pts[0].name, "barrel_tip");
        assert!((pts[0].position[0] - 0.25).abs() < 1e-5);

        // Undo rename -> muzzle is back.
        assert!(crate::command::undo_world(&mut world));
        let (_, pts, _) = read_mesh_attach_points(&root, &rel).expect("read after undo rename");
        assert_eq!(pts[0].name, "muzzle");

        // Undo move -> original position is back.
        assert!(crate::command::undo_world(&mut world));
        let (_, pts, _) = read_mesh_attach_points(&root, &rel).expect("read after undo move");
        assert!((pts[0].position[1] - 1.5).abs() < 1e-5);

        // Undo add -> attach_points gone, unrelated settings intact.
        assert!(crate::command::undo_world(&mut world));
        let (_, pts, settings) = read_mesh_attach_points(&root, &rel).expect("read after undo add");
        assert!(pts.is_empty());
        assert_eq!(
            settings.as_deref(),
            Some("(forward: Keep, scale: 1.25, meshlets: true)")
        );

        // Redo all 3 steps up to barrel_tip, then reimport through cook to verify cooked sockets.
        assert!(crate::command::redo_world(&mut world));
        assert!(crate::command::redo_world(&mut world));
        assert!(crate::command::redo_world(&mut world));
        let meta = MetaSidecar::from_ron(&std::fs::read(&meta_file).expect("meta")).expect("parse");
        let imported = regia_asset_pipeline::import_gltf_path(
            &root.join(&rel),
            meta.id,
            regia_asset_pipeline::Forward::Convert,
            "linux",
            meta.settings.as_deref(),
            regia_asset_pipeline::project_texture_quality::default_texture_quality(),
        )
        .expect("cook after attach point edit");
        let tip = imported
            .sockets
            .sockets
            .iter()
            .find(|s| s.name == "barrel_tip")
            .expect("cooked socket barrel_tip");
        assert!((tip.local_matrix[12] - 0.25).abs() < 1e-5);
        assert!((tip.local_matrix[13] - 1.75).abs() < 1e-5);
        assert!((tip.local_matrix[14] - (-2.5)).abs() < 1e-5);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kib_static_attachment_import_refusals_keep_meta_and_undo_unchanged() {
        let (mut world, root, rel) = test_world("kib-attach-refusals");
        let meta_file = meta_path_for(&root.join(&rel));

        editor_mesh_attach_points(
            &mut world,
            &json!({ "action": "add", "path": &rel, "name": "mount" }),
        )
        .expect("seed mount");
        let before_bytes = std::fs::read(&meta_file).expect("bytes");
        let before_undo = world.resource::<UndoStack>().undo_depth();

        assert_eq!(
            reason_of(editor_mesh_attach_points(
                &mut world,
                &json!({ "action": "add", "path": &rel, "name": "mount" })
            )),
            "attach_point_duplicate"
        );
        assert_eq!(
            reason_of(editor_mesh_attach_points(
                &mut world,
                &json!({ "action": "add", "path": &rel, "name": " " })
            )),
            "attach_point_name_invalid"
        );
        assert_eq!(
            reason_of(editor_mesh_attach_points(
                &mut world,
                &json!({ "action": "add", "path": &rel, "name": "bad_q", "rotation": [0.0, 0.0, 0.0, 0.0] })
            )),
            "attach_point_transform_invalid"
        );
        assert_eq!(
            reason_of(editor_mesh_attach_points(
                &mut world,
                &json!({ "action": "move", "path": &rel, "name": "missing", "position": [1.0, 0.0, 0.0] })
            )),
            "attach_point_not_found"
        );
        assert_eq!(
            reason_of(editor_mesh_attach_points(
                &mut world,
                &json!({ "action": "remove", "path": &rel, "name": "missing" })
            )),
            "attach_point_not_found"
        );
        assert_eq!(
            reason_of(editor_mesh_attach_points(
                &mut world,
                &json!({ "action": "bogus", "path": &rel })
            )),
            "attach_point_action_unknown"
        );
        assert_eq!(
            reason_of(editor_mesh_attach_points(
                &mut world,
                &json!({ "action": "list", "path": "assets/not_a_mesh.png" })
            )),
            "attach_point_not_mesh"
        );
        assert_eq!(
            reason_of(editor_mesh_attach_points(
                &mut world,
                &json!({ "action": "list", "path": "../escape.glb" })
            )),
            "path_outside_project"
        );

        assert_eq!(std::fs::read(&meta_file).expect("after"), before_bytes);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), before_undo);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kib_static_attachment_import_inspector_targets_and_attach_snap() {
        let (mut world, root, rel) = test_world("kib-attach-inspector");
        editor_mesh_attach_points(
            &mut world,
            &json!({
                "action": "add",
                "path": &rel,
                "name": "hardpoint_top",
                "position": [0.0, 2.0, 0.5],
                "rotation": [0.0, 0.707_106_77, 0.0, 0.707_106_77],
            }),
        )
        .expect("add hardpoint");

        let parent = world
            .spawn((Transform::default(), MeshSource::new(&rel, "")))
            .id();
        let child = world
            .spawn((
                Transform::from_translation(Vec3::new(9.0, 9.0, 9.0)),
                ChildOf(parent),
            ))
            .id();

        let listed = editor_mesh_attach_points(
            &mut world,
            &json!({ "action": "targets", "entity": child.to_bits() }),
        )
        .expect("targets");
        assert_eq!(listed["source"], "parent");
        assert_eq!(listed["mesh_path"], rel);
        assert_eq!(listed["targets"][0]["name"], "hardpoint_top");

        let attached = editor_mesh_attach_points(
            &mut world,
            &json!({ "action": "attach", "entity": child.to_bits(), "name": "hardpoint_top" }),
        )
        .expect("attach");
        assert_eq!(attached["name"], "hardpoint_top");
        let tf = world.get::<Transform>(child).expect("transform");
        assert!((tf.translation - Vec3::new(0.0, 2.0, 0.5)).length() < 1e-5);
        assert!(
            tf.rotation
                .dot(Quat::from_xyzw(0.0, 0.707_106_77, 0.0, 0.707_106_77))
                .abs()
                > 0.9999
        );

        // Undo snaps the child back to its previous transform.
        assert!(crate::command::undo_world(&mut world));
        let reverted = world.get::<Transform>(child).expect("reverted");
        assert!((reverted.translation - Vec3::new(9.0, 9.0, 9.0)).length() < 1e-5);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn kib_static_attachment_import_reimport_dialog_preserves_attach_points_and_unrelated() {
        let (mut world, root, rel) = test_world("kib-attach-reimport");
        editor_mesh_attach_points(
            &mut world,
            &json!({
                "action": "add",
                "path": &rel,
                "name": "muzzle",
                "position": [0.0, 1.0, 0.0],
                "rotation": [0.0, 0.0, 0.0, 1.0],
            }),
        )
        .expect("add muzzle");

        let mut dialog = crate::import_dialog::ImportDialog::default();
        dialog.open_reimport(&root, &rel).expect("open reimport");
        let text = dialog.files[0].settings_text().expect("settings_text");
        assert!(
            text.contains("attach_points"),
            "reimport kept attach_points: {text}"
        );
        assert!(text.contains("muzzle"), "reimport kept muzzle: {text}");
        assert!(text.contains("forward: Keep"), "reimport kept forward: {text}");
        assert!(text.contains("scale: 1.25"), "reimport kept scale: {text}");
        assert!(text.contains("meshlets: true"), "reimport kept meshlets: {text}");

        let _ = std::fs::remove_dir_all(&root);
    }

    /// An edit whose `.meta` cannot be written is an error and leaves no undo step.
    #[test]
    fn attach_point_edit_reports_a_meta_it_cannot_write() {
        let (mut world, root, rel) = test_world("attach-write-blocked");
        crate::atomic_write::set_locked_by_others(
            &root,
            BTreeMap::from([(format!("{rel}.meta"), "alice".to_string())]),
        );
        let result = call_method(
            &mut world,
            json!({ "action": "add", "path": &rel, "name": "muzzle" }),
        );
        crate::atomic_write::set_locked_by_others(&root, BTreeMap::new());
        assert_eq!(reason_of(result), "attach_point_io");
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Undo and redo change only the attachment points of a `.meta` that was rewritten since, and
    /// refuse when the attachment points themselves changed on disk.
    #[test]
    fn attach_point_history_keeps_external_meta_changes() {
        let (mut world, root, rel) = test_world("attach-undo-external");
        let file = meta_path_for(&root.join(&rel));
        call_method(
            &mut world,
            json!({ "action": "add", "path": &rel, "name": "muzzle" }),
        )
        .expect("add");
        let read = || MetaSidecar::from_ron(&std::fs::read(&file).expect("read")).expect("meta");
        let names = || {
            static_attach_points(read().settings.as_deref())
                .expect("points")
                .into_iter()
                .map(|p| p.name)
                .collect::<Vec<_>>()
        };
        // Another writer changes the importer id and keeps the points.
        let mut other = read();
        other.importer = "external".into();
        std::fs::write(&file, other.to_ron_string().expect("ron")).expect("external");
        assert!(crate::command::undo_world(&mut world));
        assert_eq!((read().importer.as_str(), names().len()), ("external", 0));
        assert!(crate::command::redo_world(&mut world));
        assert_eq!(read().importer, "external");
        assert_eq!(names(), ["muzzle"]);

        // Another writer changes the points: undo refuses and the entry stays.
        let mut other = read();
        let points = [StaticAttachPoint::new(
            "theirs",
            [1.0, 0.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        )];
        other.settings = with_static_attach_points(other.settings.as_deref(), &points).expect("settings");
        std::fs::write(&file, other.to_ron_string().expect("ron")).expect("external");
        assert!(!crate::command::undo_world(&mut world));
        assert_eq!(names(), ["theirs"]);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Several edits of one mesh in one transaction undo and redo as one step.
    #[test]
    fn attach_point_steps_of_one_transaction_undo_together() {
        let (mut world, root, rel) = test_world("attach-transaction");
        world
            .resource_mut::<UndoStack>()
            .transaction_begin("two points")
            .expect("begin");
        for name in ["muzzle", "grip"] {
            call_method(&mut world, json!({ "action": "add", "path": &rel, "name": name })).expect("add");
        }
        world
            .resource_mut::<UndoStack>()
            .transaction_commit()
            .expect("commit");
        let count = || read_mesh_attach_points(&root, &rel).expect("read").1.len();
        assert_eq!(count(), 2);
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(count(), 0);
        assert!(crate::command::redo_world(&mut world));
        assert_eq!(count(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
