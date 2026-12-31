// SPDX-License-Identifier: MPL-2.0
//! The polygon-modeling mode of the viewport (spec 127 § 8, § 9; ADR-10879): the open modeling
//! document, vertex / edge / face selection and picking, the tools (Extrude, Bevel, Loop Cut,
//! Delete) and the Move / Rotate / Scale gizmo path over the `regia_gen::edit` kernel.
//!
//! - **Document.** [`ModelingDocument`] (a world resource) holds the kernel's
//!   [`EditMesh`], loaded through the saved-document type of
//!   `regia_asset_pipeline::modeling_document` (`.model.ron`, `modeling-document` v1, ADR-10789)
//!   or seeded from one of its primitives. It carries the selection, a revision counter, a dirty
//!   flag and the connectivity view cached per revision. The document's object space is the
//!   world space of the viewport.
//! - **One code path.** Every edit — a key, a toolbar button, a pointer drag — goes through
//!   [`apply_tool`], [`nudge`] or the drag functions, which call the kernel op and record one
//!   [`ModelEdit`] (before/after snapshots, spec 127 § 6) on the shared
//!   [`UndoStack`]. A drag previews on the document and records one
//!   entry when it ends; Escape restores the drag's start.
//! - **Selection** survives tool changes ([`set_tool`] never touches it); an edit re-emits it,
//!   and undo restores what was selected when the edit was made.
//! - **Keyboard** ([`ModelKey`]): `1` / `2` / `3` vertex / edge / face mode; `Q` / `W` / `E` / `R`
//!   select / move / rotate / scale (the editor's gizmo letters); `Ctrl+E` extrude, `Ctrl+B`
//!   bevel, `Ctrl+R` loop cut; `]` / `[` select the next / previous element (`Shift` extends);
//!   `Ctrl+A` selects every element of the mode, `Alt+A` clears; `Enter` applies the active tool
//!   with its typed value, `+` / `-` change that value, `,` / `.` the bevel segments; arrows and
//!   Page Up / Page Down nudge the selection with Move, Rotate and Scale; `X` / `Y` / `Z` constrain
//!   the gizmo axis; `Delete` deletes the selected faces or vertices; `Escape` cancels a drag,
//!   else returns to Select.
//! - **Per-frame bounds.** With the mode off or no document open, nothing here runs per frame
//!   ([`ModelingMode::frame_work`] stays put). Picking runs on pointer events only; the preview
//!   mesh rebuilds once per document revision ([`preview_mesh`]).

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use regia_asset_pipeline::modeling_document::{
    ModelingDocumentError, ModelingDocumentFile, PrimitiveShape, seed_primitive,
};
use regia_core::math::{Vec2, Vec3, det};
use regia_ecs::prelude::*;
use regia_gen::GenError;
use regia_gen::edit::{self, Connectivity, DeleteSelection, EditMesh};
use regia_render::LabVertex;

use crate::command::{EditorCommand, UndoStack};
use crate::viewport::{EditorCamera, pick_ray, project_to_screen};

/// The pick radius at `appearance.ui_scale` 1, in logical pixels (spec 127 § 8).
pub const PICK_RADIUS_PX: f32 = 10.0;

/// Pointer travel, in logical pixels, after which a press becomes a drag instead of a click.
pub const DRAG_THRESHOLD_PX: f32 = 3.0;

/// Documents at or under this vertex count rebuild their preview on the edit frame (spec 127 § 9).
pub const SYNC_PREVIEW_VERTICES: usize = 65_536;

// Session tokens scope commands and preview uploads across documents and worlds.
static NEXT_TOKEN: AtomicU64 = AtomicU64::new(1);

fn next_token() -> u64 {
    NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)
}

/// The mesh key namespace of the modeling preview (xor a fresh token on every mesh change).
pub const MODEL_PREVIEW_MESH_KEY: u64 = 0x4d4f_4445_4c00_0000;

/// The object key of the modeling preview in the viewport renderer.
pub const MODEL_PREVIEW_OBJECT_KEY: u64 = 0x4d4f_4445_4c4f_424a;

// ---------------------------------------------------------------------------------------------
// Errors

/// Agent-style error codes of the modeling mode (spec 127 § 11, `book/agents/polygon-modeling.md`).
pub mod codes {
    /// No modeling document is open.
    pub const NO_DOCUMENT: &str = "model_no_document";
    /// The selection does not fit the tool (empty, wrong mode, out of range).
    pub const BAD_SELECTION: &str = "model_bad_selection";
    /// The kernel refused an input (`GenError::InvalidInput`).
    pub const INVALID_INPUT: &str = "model_invalid_input";
    /// The bevel width flips an adjacent face (`GenError::BevelTooWide`).
    pub const BEVEL_TOO_WIDE: &str = "model_bevel_too_wide";
    /// A plane cut does not close (`GenError::CapNotClosed`).
    pub const CUT_NOT_CLOSED: &str = "model_cut_not_closed";
    /// A document or op limit was reached (`GenError::TooLarge`).
    pub const LIMIT_REACHED: &str = "model_limit_reached";
    /// A document failed to read or parse (`.model.ron`).
    pub const READ_FAILED: &str = "model_read_failed";
    /// A `from_asset` seed has skinning or morph targets (spec 127 § 5.9).
    pub const SKINNED_REFUSED: &str = "model_skinned_refused";
    /// An export target already exists (spec 127 § 10).
    pub const EXISTING_FILE: &str = "model_existing_file";
    /// An export job is already running (spec 127 § 11).
    pub const JOB_BUSY: &str = "model_job_busy";
}

/// Why a modeling action was refused. `code` is one of [`codes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelingError {
    /// Lowercase error code (`a-z0-9_`).
    pub code: &'static str,
    /// What went wrong, for people.
    pub message: String,
}

impl ModelingError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    fn no_document() -> Self {
        Self::new(codes::NO_DOCUMENT, "no modeling document is open")
    }

    fn bad_selection(message: impl Into<String>) -> Self {
        Self::new(codes::BAD_SELECTION, message)
    }
}

impl std::fmt::Display for ModelingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ModelingError {}

impl From<GenError> for ModelingError {
    fn from(err: GenError) -> Self {
        let code = match &err {
            GenError::InvalidInput(_) => codes::INVALID_INPUT,
            GenError::BevelTooWide { .. } => codes::BEVEL_TOO_WIDE,
            GenError::CapNotClosed { .. } => codes::CUT_NOT_CLOSED,
            GenError::TooLarge { .. } => codes::LIMIT_REACHED,
        };
        Self::new(code, err.to_string())
    }
}

impl From<ModelingDocumentError> for ModelingError {
    fn from(err: ModelingDocumentError) -> Self {
        let code = match err.code() {
            "model_invalid_input" => codes::INVALID_INPUT,
            "model_limit_reached" => codes::LIMIT_REACHED,
            "model_skinned_refused" => codes::SKINNED_REFUSED,
            _ => codes::READ_FAILED,
        };
        Self::new(code, err.to_string())
    }
}

// ---------------------------------------------------------------------------------------------
// Selection

/// Which elements a click and the keyboard select (spec 127 § 4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SelectMode {
    /// Vertices (welded positions: moving one moves every vertex at the same position).
    Vertex,
    /// Edges, stored with the lesser vertex index first.
    Edge,
    /// Faces (triangles).
    #[default]
    Face,
}

impl SelectMode {
    /// Every mode, in key order (`1`, `2`, `3`).
    pub const ALL: [Self; 3] = [Self::Vertex, Self::Edge, Self::Face];

    /// Stable id (`vertex`, `edge`, `face`).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Edge => "edge",
            Self::Face => "face",
        }
    }

    /// The mode named `id`.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }
}

/// The modeling selection (spec 127 § 4): session state, never saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelSelection {
    /// What clicks and the selection keys act on.
    pub mode: SelectMode,
    /// Selected vertex indices.
    pub vertices: BTreeSet<u32>,
    /// Selected edges as vertex index pairs, lesser index first.
    pub edges: BTreeSet<(u32, u32)>,
    /// Selected triangle indices.
    pub faces: BTreeSet<u32>,
}

impl ModelSelection {
    /// Whether the current mode's set is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The size of the current mode's set.
    #[must_use]
    pub fn len(&self) -> usize {
        match self.mode {
            SelectMode::Vertex => self.vertices.len(),
            SelectMode::Edge => self.edges.len(),
            SelectMode::Face => self.faces.len(),
        }
    }

    /// Clears every set (the mode stays).
    pub fn clear(&mut self) {
        self.vertices.clear();
        self.edges.clear();
        self.faces.clear();
    }

    /// Every vertex the current mode's selection touches, ascending: the vertices themselves,
    /// the edges' ends or the faces' corners. The gizmo transforms these.
    #[must_use]
    pub fn touched_vertices(&self, mesh: &EditMesh) -> Vec<u32> {
        let mut out = BTreeSet::new();
        match self.mode {
            SelectMode::Vertex => out.extend(self.vertices.iter().copied()),
            SelectMode::Edge => {
                for &(a, b) in &self.edges {
                    out.insert(a);
                    out.insert(b);
                }
            }
            SelectMode::Face => {
                for &f in &self.faces {
                    if let Some(tri) = mesh.triangles.get(f as usize) {
                        out.extend(tri.iter().copied());
                    }
                }
            }
        }
        out.into_iter().collect()
    }

    /// Drops entries that no longer exist in `mesh` (after an edit renumbered it).
    pub fn retain_valid(&mut self, mesh: &EditMesh) {
        let (v, t) = (mesh.positions.len() as u32, mesh.triangles.len() as u32);
        self.vertices.retain(|&i| i < v);
        self.edges.retain(|&(a, b)| a < v && b < v);
        self.faces.retain(|&f| f < t);
    }
}

/// A picked element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPick {
    /// A vertex index.
    Vertex(u32),
    /// An edge, lesser vertex index first.
    Edge(u32, u32),
    /// A triangle index.
    Face(u32),
}

/// How a pick changes the selection (spec 127 § 8: Shift extends, Ctrl removes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectOp {
    /// The pick becomes the selection (an empty pick clears it).
    Replace,
    /// The pick joins the selection.
    Add,
    /// The pick leaves the selection.
    Remove,
}

// ---------------------------------------------------------------------------------------------
// Document

/// The open modeling document (spec 127 § 6): a world resource.
#[derive(Resource, Debug, Clone)]
pub struct ModelingDocument {
    identity: u64,
    preview_token: u64,
    file: ModelingDocumentFile,
    mesh: Arc<EditMesh>,
    uv_data: Arc<crate::uv_editor::ModelUvData>,
    /// Project-relative `.model.ron` path when opened from or saved to disk.
    document_path: Option<String>,
    /// The selection.
    pub selection: ModelSelection,
    revision: u64,
    dirty: bool,
    connectivity: Option<(u64, Arc<Connectivity>)>,
}

impl ModelingDocument {
    /// A document from a saved `.model.ron` value (its mesh, extra UV channels and seam edges
    /// validated by the document rules).
    ///
    /// # Errors
    ///
    /// [`codes::INVALID_INPUT`] or [`codes::LIMIT_REACHED`] when the mesh or UV data breaks the
    /// document rules.
    pub fn from_file(file: ModelingDocumentFile) -> Result<Self, ModelingError> {
        let extra = file.extra_uvs.clone();
        Self::from_file_with_uv(file, extra)
    }

    /// A document from a saved `.model.ron` value plus extra UV channels (`TEXCOORD_1..`).
    ///
    /// # Errors
    ///
    /// [`codes::INVALID_INPUT`] or [`codes::LIMIT_REACHED`] when the mesh or extra UV channels
    /// break the document rules.
    pub fn from_file_with_uv(
        file: ModelingDocumentFile,
        extra_uv_channels: Vec<Vec<[f32; 2]>>,
    ) -> Result<Self, ModelingError> {
        let mesh = file.edit_mesh();
        mesh.validate()?;
        let seams: BTreeSet<(u32, u32)> = file
            .uv_seams
            .iter()
            .filter_map(|&[a, b]| (a != b).then_some((a.min(b), a.max(b))))
            .collect();
        let uv_data = crate::uv_editor::ModelUvData {
            extra_channels: extra_uv_channels,
            seams,
        };
        uv_data.validate(&mesh).map_err(|e| {
            let code = if e.code == crate::uv_editor::codes::LIMIT_REACHED {
                codes::LIMIT_REACHED
            } else {
                codes::INVALID_INPUT
            };
            ModelingError::new(code, e.message)
        })?;
        Ok(Self {
            identity: next_token(),
            preview_token: next_token(),
            file,
            mesh: Arc::new(mesh),
            uv_data: Arc::new(uv_data),
            document_path: None,
            selection: ModelSelection::default(),
            revision: 1,
            dirty: false,
            connectivity: None,
        })
    }

    /// A document from `.model.ron` text (`ModelingDocumentFile::from_ron`, version peeked first).
    ///
    /// # Errors
    ///
    /// The format's refusals mapped to [`codes`].
    pub fn from_ron(text: &str) -> Result<Self, ModelingError> {
        Self::from_file(ModelingDocumentFile::from_ron(text)?)
    }

    /// Reads a `.model.ron` file.
    ///
    /// # Errors
    ///
    /// [`codes::READ_FAILED`] when the file does not read, else as [`ModelingDocument::from_ron`].
    pub fn open(path: &Path) -> Result<Self, ModelingError> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ModelingError::new(codes::READ_FAILED, format!("{}: {e}", path.display())))?;
        Self::from_ron(&text)
    }

    /// A new document seeded from a `regia_gen` primitive (spec 127 § 5.9).
    ///
    /// # Errors
    ///
    /// The seed's refusals mapped to [`codes`].
    pub fn seed(shape: PrimitiveShape, size: [f32; 3]) -> Result<Self, ModelingError> {
        Self::from_file(seed_primitive(shape, size)?)
    }

    /// The session-local id of this open document: undo entries and export jobs name it, and it
    /// changes every time a document is opened.
    #[must_use]
    pub fn identity(&self) -> u64 {
        self.identity
    }

    /// The project-relative path the document was last exported to (saved with it).
    #[must_use]
    pub fn export_path(&self) -> Option<&str> {
        self.file.export.as_deref()
    }

    /// Records the path an export wrote. Exporting is not a mesh edit: no revision, undo entry
    /// or dirty change.
    pub(crate) fn record_export(&mut self, path: String) {
        self.file.export = Some(path);
    }

    /// The current mesh.
    #[must_use]
    pub fn mesh(&self) -> &EditMesh {
        &self.mesh
    }

    /// The current mesh snapshot (shared with undo entries).
    #[must_use]
    pub fn mesh_arc(&self) -> Arc<EditMesh> {
        Arc::clone(&self.mesh)
    }

    /// The document's extra UV channels (`TEXCOORD_1..`) and marked seam edges.
    #[must_use]
    pub fn uv_data(&self) -> &crate::uv_editor::ModelUvData {
        &self.uv_data
    }

    /// The document's UV side data snapshot (shared with undo entries and export jobs).
    #[must_use]
    pub fn uv_data_arc(&self) -> Arc<crate::uv_editor::ModelUvData> {
        Arc::clone(&self.uv_data)
    }

    /// Total UV channels on this document (`0` when `mesh.uvs` is empty).
    #[must_use]
    pub fn uv_channel_count(&self) -> usize {
        self.uv_data.channel_count(&self.mesh)
    }

    /// Returns UV channel `index` (`0` is `EditMesh::uvs`; `1..` are extra channels).
    #[must_use]
    pub fn uv_channel(&self, index: usize) -> Option<&[[f32; 2]]> {
        self.uv_data.channel(&self.mesh, index)
    }

    /// Extra UV channels beyond UV0 (`TEXCOORD_1..`).
    #[must_use]
    pub fn extra_uv_channels(&self) -> &[Vec<[f32; 2]>] {
        &self.uv_data.extra_channels
    }

    /// Marked UV seam edges as canonical `(a, b)` vertex index pairs.
    #[must_use]
    pub fn uv_seams(&self) -> &BTreeSet<(u32, u32)> {
        &self.uv_data.seams
    }

    /// The revision: it grows on every change of the mesh (edit, undo, redo, drag preview).
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the mesh changed since the document was opened or last marked saved.
    #[must_use]
    pub fn dirty(&self) -> bool {
        self.dirty
    }

    /// Marks the current mesh as not saved (a recovered document, which its file does not hold yet).
    pub fn mark_unsaved(&mut self) {
        self.dirty = true;
    }

    /// Marks the current mesh as saved.
    pub fn mark_saved(&mut self) {
        self.dirty = false;
    }

    /// The project-relative `.model.ron` path this document was opened from or saved to.
    #[must_use]
    pub fn document_path(&self) -> Option<&str> {
        self.document_path.as_deref()
    }

    /// Records the project-relative `.model.ron` path for Save and Save all.
    pub fn set_document_path(&mut self, path: Option<String>) {
        self.document_path = path;
    }

    /// The saved form of the current state (seed provenance, export path, extra UV channels and
    /// canonical seam edges kept).
    #[must_use]
    pub fn to_file(&self) -> ModelingDocumentFile {
        let seams: Vec<[u32; 2]> = self.uv_data.seams.iter().map(|&(a, b)| [a, b]).collect();
        ModelingDocumentFile::new_with_uv(
            self.file.seed.clone(),
            self.file.export.clone(),
            (*self.mesh).clone(),
            self.uv_data.extra_channels.clone(),
            seams,
        )
    }

    /// The connectivity view of the current revision, built on first use and cached until the
    /// next change (spec 127 § 4).
    ///
    /// # Errors
    ///
    /// As `regia_gen::edit::connectivity`.
    pub fn connectivity(&mut self) -> Result<Arc<Connectivity>, ModelingError> {
        if let Some((rev, conn)) = &self.connectivity
            && *rev == self.revision
        {
            return Ok(Arc::clone(conn));
        }
        let conn = Arc::new(edit::connectivity(&self.mesh)?);
        self.connectivity = Some((self.revision, Arc::clone(&conn)));
        Ok(conn)
    }

    /// Replaces the mesh, UV side data and selection (an edit, an undo or a drag preview).
    fn set_state_with_uv(
        &mut self,
        mesh: Arc<EditMesh>,
        uv_data: Arc<crate::uv_editor::ModelUvData>,
        selection: ModelSelection,
    ) {
        self.mesh = mesh;
        self.uv_data = uv_data;
        self.selection = selection;
        self.selection.retain_valid(&self.mesh);
        self.revision += 1;
        self.preview_token = next_token();
        self.dirty = true;
        self.connectivity = None;
    }

    /// Replaces the mesh and selection, reconciling extra UV channels and seams with the new mesh.
    fn set_state(&mut self, mesh: Arc<EditMesh>, selection: ModelSelection) {
        let mut uv_next = (*self.uv_data).clone();
        uv_next.reconcile_with_mesh(&mesh);
        let uv_arc = if uv_next == *self.uv_data {
            Arc::clone(&self.uv_data)
        } else {
            Arc::new(uv_next)
        };
        self.set_state_with_uv(mesh, uv_arc, selection);
    }
}

/// Opens `document` as the world's modeling document, replacing any open one.
pub fn open_document(world: &mut World, mut document: ModelingDocument) {
    crate::model_subdivision::clear_document(world);
    document.identity = next_token();
    document.preview_token = next_token();
    let uv_count = document.uv_channel_count();
    world.insert_resource(document);
    let mut mode = world.get_resource_or_insert_with(ModelingMode::default);
    mode.drag = None;
    mode.hover = None;
    mode.last_pointer = None;
    mode.press = None;
    mode.press_pane = None;
    mode.preview = None;
    if let Some(mut uv) = world.get_resource_mut::<crate::uv_editor::UvEditorState>() {
        uv.active_channel = if uv_count == 0 {
            0
        } else {
            uv.active_channel.min(uv_count - 1)
        };
        uv.selection.clear();
        uv.projection_gizmo = crate::uv_editor::UvProjectionGizmo::default();
        uv.last_error = None;
    }
}

/// Closes the open modeling document: a running drag is cancelled and the document is removed.
/// Closing is not an edit: it adds no undo entry, and the closed document's entries stop
/// applying (they name its identity).
pub fn close_document(world: &mut World) {
    crate::uv_editor::cancel_projection_gizmo_drag(world);
    cancel_drag(world);
    world.remove_resource::<ModelingDocument>();
    crate::model_subdivision::clear_document(world);
    if let Some(mut mode) = world.get_resource_mut::<ModelingMode>() {
        mode.hover = None;
        mode.last_pointer = None;
        mode.press = None;
        mode.press_pane = None;
        mode.preview = None;
        mode.last_error = None;
    }
    if let Some(mut uv) = world.get_resource_mut::<crate::uv_editor::UvEditorState>() {
        uv.active_channel = 0;
        uv.selection.clear();
        uv.projection_gizmo = crate::uv_editor::UvProjectionGizmo::default();
        uv.last_error = None;
    }
}

/// Restores `mesh`, `uv_data` and `selection` on the open [`ModelingDocument`] when its session
/// identity matches `document_id` (used by 3D UV projection gizmo drags and undo/redo).
pub(crate) fn restore_document_uv_state(
    world: &mut World,
    document_id: u64,
    mesh: Arc<EditMesh>,
    uv_data: Arc<crate::uv_editor::ModelUvData>,
    selection: ModelSelection,
) {
    if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>()
        && doc.identity == document_id
    {
        doc.set_state_with_uv(mesh, uv_data, selection);
        invalidate_hover(world);
    }
}

// ---------------------------------------------------------------------------------------------
// Undo

/// One modeling edit on the shared undo stack (spec 127 § 6): before/after mesh and UV side-data
/// snapshots shared through `Arc`, and the selection before and after.
#[derive(Debug, Clone)]
pub struct ModelEdit {
    document: u64,
    before: Arc<EditMesh>,
    after: Arc<EditMesh>,
    uv_before: Arc<crate::uv_editor::ModelUvData>,
    uv_after: Arc<crate::uv_editor::ModelUvData>,
    selection_before: ModelSelection,
    selection_after: ModelSelection,
    label: String,
    /// Consecutive transform edits of one drag carry the same id and merge into one entry.
    drag: Option<u64>,
}

impl ModelEdit {
    /// The mesh after the edit.
    #[must_use]
    pub fn after(&self) -> &EditMesh {
        &self.after
    }

    /// The mesh before the edit.
    #[must_use]
    pub fn before(&self) -> &EditMesh {
        &self.before
    }
}

impl EditorCommand for ModelEdit {
    fn apply(&mut self, world: &mut World) {
        if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>()
            && doc.identity == self.document
        {
            doc.set_state_with_uv(
                Arc::clone(&self.after),
                Arc::clone(&self.uv_after),
                self.selection_after.clone(),
            );
            invalidate_hover(world);
        }
    }

    fn revert(&mut self, world: &mut World) {
        if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>()
            && doc.identity == self.document
        {
            doc.set_state_with_uv(
                Arc::clone(&self.before),
                Arc::clone(&self.uv_before),
                self.selection_before.clone(),
            );
            invalidate_hover(world);
        }
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = crate::command::downcast_to::<ModelEdit>(next) else {
            return false;
        };
        if self.document != next.document
            || self.drag.is_none()
            || self.drag != next.drag
            || !Arc::ptr_eq(&self.after, &next.before)
            || !Arc::ptr_eq(&self.uv_after, &next.uv_before)
        {
            return false;
        }
        self.after = Arc::clone(&next.after);
        self.uv_after = Arc::clone(&next.uv_after);
        self.selection_after = next.selection_after.clone();
        true
    }

    // The modeling document is not the level: its edits never mark the level dirty.
    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }
}

/// Records an applied edit: sets the document and pushes one sealed undo entry.
pub(crate) fn commit(world: &mut World, label: String, after: EditMesh, selection_after: ModelSelection) {
    let Some(mut doc) = world.get_resource_mut::<ModelingDocument>() else {
        return;
    };
    let document = doc.identity;
    let before = doc.mesh_arc();
    let uv_before = doc.uv_data_arc();
    let selection_before = doc.selection.clone();
    let after = Arc::new(after);
    doc.set_state(Arc::clone(&after), selection_after);
    let uv_after = doc.uv_data_arc();
    let selection_after = doc.selection.clone();
    invalidate_hover(world);
    push_edit(
        world,
        ModelEdit {
            document,
            before,
            after,
            uv_before,
            uv_after,
            selection_before,
            selection_after,
            label,
            drag: None,
        },
    );
}

/// Records an applied edit with explicit UV side data (extra channels and seams). When `drag` is
/// `Some(id)`, consecutive edits with the same id coalesce on the global undo stack; when `None`,
/// the entry is sealed as a discrete undo step.
pub(crate) fn commit_with_uv(
    world: &mut World,
    label: String,
    after: EditMesh,
    uv_after: crate::uv_editor::ModelUvData,
    selection_after: ModelSelection,
    drag: Option<u64>,
) {
    let Some(mut doc) = world.get_resource_mut::<ModelingDocument>() else {
        return;
    };
    let document = doc.identity;
    let before = doc.mesh_arc();
    let uv_before = doc.uv_data_arc();
    let selection_before = doc.selection.clone();
    let after = Arc::new(after);
    let uv_after = Arc::new(uv_after);
    doc.set_state_with_uv(Arc::clone(&after), Arc::clone(&uv_after), selection_after);
    let selection_after = doc.selection.clone();
    invalidate_hover(world);
    let edit = ModelEdit {
        document,
        before,
        after,
        uv_before,
        uv_after,
        selection_before,
        selection_after,
        label,
        drag,
    };
    if drag.is_some() {
        let mut undo = world.get_resource_or_insert_with(UndoStack::new);
        undo.push(Box::new(edit));
    } else {
        push_edit(world, edit);
    }
}

fn push_edit(world: &mut World, edit: ModelEdit) {
    let mut undo = world.get_resource_or_insert_with(UndoStack::new);
    undo.seal();
    undo.push(Box::new(edit));
    undo.seal();
}

fn invalidate_hover(world: &mut World) {
    if let Some(mut mode) = world.get_resource_mut::<ModelingMode>() {
        mode.hover = None;
        // Keep the last position: a stationary pointer must not start another pick merely
        // because the mesh changed. The next pointer move will establish a fresh hover.
    }
}

// ---------------------------------------------------------------------------------------------
// Mode, tools and settings

/// The modeling tools (spec 127 § 8).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ModelTool {
    /// Click to select.
    #[default]
    Select,
    /// Move the selection (gizmo translate).
    Move,
    /// Rotate the selection about its pivot.
    Rotate,
    /// Scale the selection about its pivot.
    Scale,
    /// Extrude the selected faces (or boundary edges) along their normal.
    Extrude,
    /// Bevel the selected edges.
    Bevel,
    /// Insert edge loops across the quad ring of an edge.
    LoopCut,
}

impl ModelTool {
    /// Every tool, in toolbar order.
    pub const ALL: [Self; 7] = [
        Self::Select,
        Self::Move,
        Self::Rotate,
        Self::Scale,
        Self::Extrude,
        Self::Bevel,
        Self::LoopCut,
    ];

    /// Stable id.
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Select => "select",
            Self::Move => "move",
            Self::Rotate => "rotate",
            Self::Scale => "scale",
            Self::Extrude => "extrude",
            Self::Bevel => "bevel",
            Self::LoopCut => "loop_cut",
        }
    }

    /// The tool named `id`.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.id() == id)
    }

    /// User-facing name.
    #[must_use]
    pub const fn title(self) -> &'static str {
        match self {
            Self::Select => "Select",
            Self::Move => "Move",
            Self::Rotate => "Rotate",
            Self::Scale => "Scale",
            Self::Extrude => "Extrude",
            Self::Bevel => "Bevel",
            Self::LoopCut => "Loop cut",
        }
    }

    /// The default key, as shown in tooltips.
    #[must_use]
    pub const fn key_label(self) -> &'static str {
        match self {
            Self::Select => "Q",
            Self::Move => "W",
            Self::Rotate => "E",
            Self::Scale => "R",
            Self::Extrude => "Ctrl+E",
            Self::Bevel => "Ctrl+B",
            Self::LoopCut => "Ctrl+R",
        }
    }

    const fn is_gizmo(self) -> bool {
        matches!(self, Self::Move | Self::Rotate | Self::Scale)
    }
}

/// An axis constraint of the gizmo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GizmoAxis {
    /// World X.
    X,
    /// World Y.
    Y,
    /// World Z.
    Z,
}

impl GizmoAxis {
    const fn unit(self) -> [f32; 3] {
        match self {
            Self::X => [1.0, 0.0, 0.0],
            Self::Y => [0.0, 1.0, 0.0],
            Self::Z => [0.0, 0.0, 1.0],
        }
    }
}

/// The typed values of the tools (keyboard-reachable fields; spec 127 § 8).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ToolSettings {
    /// Extrude distance along the selection's normal, metres.
    pub extrude_distance: f32,
    /// Bevel width, metres.
    pub bevel_width: f32,
    /// Bevel quarter-circle segments (`1..=64`).
    pub bevel_segments: u32,
    /// Edge loops one loop cut inserts (`1..=8`).
    pub loop_cuts: u32,
    /// One Move nudge, metres.
    pub move_step: f32,
    /// One Rotate nudge, degrees.
    pub rotate_step_deg: f32,
    /// One Scale nudge: the factor is `1 + scale_step` (or its inverse).
    pub scale_step: f32,
}

impl Default for ToolSettings {
    fn default() -> Self {
        Self {
            extrude_distance: 0.25,
            bevel_width: 0.05,
            bevel_segments: 1,
            loop_cuts: 1,
            move_step: 0.1,
            rotate_step_deg: 15.0,
            scale_step: 0.1,
        }
    }
}

/// The amount of one gizmo transform.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GizmoDelta {
    /// Translate by this vector, metres.
    Translate([f32; 3]),
    /// Rotate about `axis` through the pivot by `radians`.
    Rotate {
        /// The rotation axis.
        axis: GizmoAxis,
        /// The angle, radians (counter-clockwise looking down the axis).
        radians: f32,
    },
    /// Scale about the pivot by these per-axis factors.
    Scale([f32; 3]),
}

#[derive(Debug, Clone)]
struct DragState {
    dirty: bool,
    tool: ModelTool,
    start: Arc<EditMesh>,
    uv_start: Arc<crate::uv_editor::ModelUvData>,
    selection: ModelSelection,
    vertices: Vec<u32>,
    pivot: [f32; 3],
    moved: bool,
}

/// The modeling mode's session state: a world resource (spec 127 § 8).
#[derive(Resource, Debug, Clone, Default)]
pub struct ModelingMode {
    /// Whether the Modeling editor mode is on (ADR-8197 mode `modeling`).
    pub active: bool,
    /// The active tool.
    pub tool: ModelTool,
    /// The tools' typed values.
    pub settings: ToolSettings,
    /// The gizmo's axis constraint (`None`: the view plane for Move, Y for Rotate, uniform for
    /// Scale).
    pub axis: Option<GizmoAxis>,
    /// The element under the pointer (updated on pointer moves only).
    pub hover: Option<ModelPick>,
    /// The last refusal, for the status line.
    pub last_error: Option<ModelingError>,
    /// Per-frame work done (input, overlay or preview passes that found the mode on with a
    /// document). Stays put while the mode is off or no document is open (spec 127 § 13.7).
    pub frame_work: u64,
    /// Preview mesh rebuilds (one per document revision at most).
    pub preview_rebuilds: u64,
    /// Pointer picks run (pointer events only).
    pub picks: u64,
    drag: Option<DragState>,
    last_pointer: Option<Vec2>,
    press: Option<Vec2>,
    press_pane: Option<egui::Id>,
    preview: Option<((u64, usize, u32), PreviewMesh)>,
    key_frame: Option<u64>,
    action_frame: Option<u64>,
}

/// A flat-shaded preview mesh: vertices and indices for the viewport renderer.
pub type PreviewMesh = Arc<(Vec<LabVertex>, Vec<u32>)>;

impl ModelingMode {
    /// Whether a drag is running.
    #[must_use]
    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }
}

/// Whether the mode is on with a document open: the only state in which per-frame work runs.
#[must_use]
pub fn is_live(world: &World) -> bool {
    world.get_resource::<ModelingMode>().is_some_and(|m| m.active)
        && world.contains_resource::<ModelingDocument>()
}

/// Turns the modeling mode on or off (the ADR-8197 mode switch). Leaving cancels a running drag.
pub fn set_active(world: &mut World, active: bool) {
    if !active && world.get_resource::<ModelingMode>().is_none() {
        return;
    }
    if !active {
        cancel_drag(world);
    }
    world.get_resource_or_insert_with(ModelingMode::default).active = active;
}

/// Selects the active tool. The selection is untouched (spec 127 § 8; a running drag is
/// cancelled first).
pub fn set_tool(world: &mut World, tool: ModelTool) {
    cancel_drag(world);
    let mut mode = world.get_resource_or_insert_with(ModelingMode::default);
    mode.tool = tool;
    mode.last_error = None;
}

/// Selects the selection mode. The other modes' sets are kept.
pub fn set_select_mode(world: &mut World, select: SelectMode) {
    if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>() {
        doc.selection.mode = select;
    }
}

// ---------------------------------------------------------------------------------------------
// Element lists and selection edits

/// The distinct edges of `mesh` as vertex pairs (lesser index first), one per welded position
/// pair, first-seen representative, in triangle order.
#[must_use]
pub fn edge_list(mesh: &EditMesh, conn: &Connectivity) -> Vec<(u32, u32)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for tri in &mesh.triangles {
        for k in 0..3 {
            let (a, b) = (tri[k], tri[(k + 1) % 3]);
            let (wa, wb) = (conn.welded[a as usize], conn.welded[b as usize]);
            if wa == wb {
                continue;
            }
            if seen.insert((wa.min(wb), wa.max(wb))) {
                out.push((a.min(b), a.max(b)));
            }
        }
    }
    out
}

/// Applies a pick to the selection.
pub fn select_pick(selection: &mut ModelSelection, pick: Option<ModelPick>, op: SelectOp) {
    if op == SelectOp::Replace {
        match selection.mode {
            SelectMode::Vertex => selection.vertices.clear(),
            SelectMode::Edge => selection.edges.clear(),
            SelectMode::Face => selection.faces.clear(),
        }
    }
    let Some(pick) = pick else { return };
    let remove = op == SelectOp::Remove;
    match pick {
        ModelPick::Vertex(v) => {
            selection.mode = SelectMode::Vertex;
            if remove {
                selection.vertices.remove(&v);
            } else {
                selection.vertices.insert(v);
            }
        }
        ModelPick::Edge(a, b) => {
            selection.mode = SelectMode::Edge;
            let e = (a.min(b), a.max(b));
            if remove {
                selection.edges.remove(&e);
            } else {
                selection.edges.insert(e);
            }
        }
        ModelPick::Face(f) => {
            selection.mode = SelectMode::Face;
            if remove {
                selection.faces.remove(&f);
            } else {
                selection.faces.insert(f);
            }
        }
    }
}

/// Keyboard selection: selects the element after (or before) the last selected one of the
/// current mode, wrapping; `extend` keeps the rest.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`]; the kernel's refusals while building the edge list.
pub fn select_step(world: &mut World, forward: bool, extend: bool) -> Result<(), ModelingError> {
    let mut doc = world
        .get_resource_mut::<ModelingDocument>()
        .ok_or_else(ModelingError::no_document)?;
    let mode = doc.selection.mode;
    match mode {
        SelectMode::Vertex | SelectMode::Face => {
            let count = match mode {
                SelectMode::Vertex => doc.mesh.positions.len(),
                _ => doc.mesh.triangles.len(),
            } as u32;
            if count == 0 {
                return Ok(());
            }
            let set = match mode {
                SelectMode::Vertex => &mut doc.selection.vertices,
                _ => &mut doc.selection.faces,
            };
            let next = if forward {
                set.last().map_or(0, |last| (last + 1) % count)
            } else {
                set.first().map_or(count - 1, |first| (first + count - 1) % count)
            };
            if !extend {
                set.clear();
            }
            set.insert(next);
        }
        SelectMode::Edge => {
            let conn = doc.connectivity()?;
            let edges = edge_list(&doc.mesh, &conn);
            if edges.is_empty() {
                return Ok(());
            }
            let n = edges.len();
            let position = |e: &(u32, u32)| edges.iter().position(|x| x == e);
            let last = doc.selection.edges.iter().filter_map(position).max();
            let first = doc.selection.edges.iter().filter_map(position).min();
            let next = if forward {
                last.map_or(0, |last| (last + 1) % n)
            } else {
                first.map_or(n - 1, |first| (first + n - 1) % n)
            };
            if !extend {
                doc.selection.edges.clear();
            }
            doc.selection.edges.insert(edges[next]);
        }
    }
    Ok(())
}

/// Selects every element of the current mode.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`]; the kernel's refusals while building the edge list.
pub fn select_all(world: &mut World) -> Result<(), ModelingError> {
    let mut doc = world
        .get_resource_mut::<ModelingDocument>()
        .ok_or_else(ModelingError::no_document)?;
    match doc.selection.mode {
        SelectMode::Vertex => {
            let n = doc.mesh.positions.len() as u32;
            doc.selection.vertices = (0..n).collect();
        }
        SelectMode::Face => {
            let n = doc.mesh.triangles.len() as u32;
            doc.selection.faces = (0..n).collect();
        }
        SelectMode::Edge => {
            let conn = doc.connectivity()?;
            doc.selection.edges = edge_list(&doc.mesh, &conn).into_iter().collect();
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Picking

/// The pick radius in logical pixels at `ui_scale` (spec 127 § 8: radius scaled by
/// `appearance.ui_scale`).
#[must_use]
pub fn pick_radius(ui_scale: f32) -> f32 {
    let scale = if ui_scale.is_finite() && ui_scale > 0.0 {
        ui_scale
    } else {
        1.0
    };
    PICK_RADIUS_PX * scale
}

/// The pick radius of `world`'s `appearance.ui_scale` preference.
#[must_use]
pub fn pick_radius_of(world: &World) -> f32 {
    let scale = world
        .get_resource::<crate::editor_prefs::EditorPreferences>()
        .map_or(1.0, |p| p.float("appearance.ui_scale") as f32);
    pick_radius(scale)
}

fn v3(p: [f32; 3]) -> Vec3 {
    Vec3::new(p[0], p[1], p[2])
}

/// The nearest triangle hit by a ray: `(triangle, t)`, skipping triangles `skip` rejects.
fn ray_hit(mesh: &EditMesh, origin: Vec3, dir: Vec3, skip: impl Fn(&[u32; 3]) -> bool) -> Option<(u32, f32)> {
    let mut best: Option<(u32, f32)> = None;
    for (t, tri) in mesh.triangles.iter().enumerate() {
        if skip(tri) {
            continue;
        }
        let [a, b, c] = tri.map(|i| v3(mesh.positions[i as usize]));
        if let Some(hit) = regia_pick::ray_triangle(origin, dir, a, b, c, regia_pick::FaceCull::None)
            && hit.t > 0.0
            && best.is_none_or(|(_, bt)| hit.t < bt)
        {
            best = Some((t as u32, hit.t));
        }
    }
    best
}

/// Whether `point` is hidden from the camera eye by a triangle that `skip` does not reject.
fn occluded(mesh: &EditMesh, eye: Vec3, point: Vec3, skip: impl Fn(&[u32; 3]) -> bool) -> bool {
    let to = point - eye;
    let dist = to.length();
    if dist <= 0.0 {
        return false;
    }
    ray_hit(mesh, eye, to / dist, skip).is_some_and(|(_, t)| t < dist * (1.0 - 1e-4))
}

// Invert homogeneous projection along an edge (see docs/provenance.md).
fn object_edge_parameter(camera: &EditorCamera, size: Vec2, a: Vec3, b: Vec3, t: f32) -> f32 {
    let vp = camera.view_projection(size.x / size.y.max(1.0));
    let wa = (vp * a.extend(1.0)).w;
    let wb = (vp * b.extend(1.0)).w;
    // Both endpoints have already passed project_to_screen's positive-w check.
    t * wa / ((1.0 - t) * wb + t * wa)
}

/// Squared distance from `p` to the segment `a`-`b` and the parameter of the closest point.
fn segment_distance2(p: Vec2, a: Vec2, b: Vec2) -> (f32, f32) {
    let ab = b - a;
    let len2 = ab.length_squared();
    let t = if len2 > 0.0 {
        ((p - a).dot(ab) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    ((a + ab * t - p).length_squared(), t)
}

/// Picks the element of `mode` under `pixel` (spec 127 § 8): a face by ray cast against the
/// document, a vertex by its depth-tested screen projection within `radius` pixels, an edge by
/// its projected segment's distance within `radius` (depth-tested at the closest point). Ties go
/// to the lower index.
#[must_use]
pub fn pick(
    mesh: &EditMesh,
    conn: &Connectivity,
    mode: SelectMode,
    camera: &EditorCamera,
    pixel: Vec2,
    size: Vec2,
    radius: f32,
) -> Option<ModelPick> {
    let _span = tracing::trace_span!("regia_editor::model_pick").entered();
    let eye = camera.eye();
    match mode {
        SelectMode::Face => {
            let (origin, dir) = pick_ray(camera, pixel, size);
            ray_hit(mesh, origin, dir, |_| false).map(|(t, _)| ModelPick::Face(t))
        }
        SelectMode::Vertex => {
            let mut candidates: Vec<(f32, u32)> = Vec::new();
            for (i, p) in mesh.positions.iter().enumerate() {
                if let Some(s) = project_to_screen(camera, v3(*p), size) {
                    let d2 = (s - pixel).length_squared();
                    if d2 <= radius * radius {
                        candidates.push((d2, i as u32));
                    }
                }
            }
            candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
            candidates.into_iter().find_map(|(_, v)| {
                let w = conn.welded[v as usize];
                let hidden = occluded(mesh, eye, v3(mesh.positions[v as usize]), |tri| {
                    tri.iter().any(|&i| conn.welded[i as usize] == w)
                });
                (!hidden).then_some(ModelPick::Vertex(v))
            })
        }
        SelectMode::Edge => {
            let mut candidates: Vec<(f32, (u32, u32), f32)> = Vec::new();
            for (a, b) in edge_list(mesh, conn) {
                let (pa, pb) = (v3(mesh.positions[a as usize]), v3(mesh.positions[b as usize]));
                let (Some(sa), Some(sb)) = (
                    project_to_screen(camera, pa, size),
                    project_to_screen(camera, pb, size),
                ) else {
                    continue;
                };
                let (d2, t) = segment_distance2(pixel, sa, sb);
                if d2 <= radius * radius {
                    candidates.push((d2, (a, b), object_edge_parameter(camera, size, pa, pb, t)));
                }
            }
            candidates.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)));
            candidates.into_iter().find_map(|(_, (a, b), t)| {
                let (wa, wb) = (conn.welded[a as usize], conn.welded[b as usize]);
                let point = v3(mesh.positions[a as usize]).lerp(v3(mesh.positions[b as usize]), t);
                let hidden = occluded(mesh, eye, point, |tri| {
                    tri.iter()
                        .any(|&i| conn.welded[i as usize] == wa || conn.welded[i as usize] == wb)
                });
                (!hidden).then_some(ModelPick::Edge(a, b))
            })
        }
    }
}

/// A pointer click in the modeling mode: picks in the selection's mode and applies `op`.
/// Returns the pick.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`]; the kernel's refusals while building connectivity.
pub fn click(
    world: &mut World,
    camera: &EditorCamera,
    pixel: Vec2,
    size: Vec2,
    op: SelectOp,
) -> Result<Option<ModelPick>, ModelingError> {
    let radius = pick_radius_of(world);
    let mut doc = world
        .get_resource_mut::<ModelingDocument>()
        .ok_or_else(ModelingError::no_document)?;
    let conn = doc.connectivity()?;
    let hit = pick(&doc.mesh, &conn, doc.selection.mode, camera, pixel, size, radius);
    // A click on nothing with Shift or Ctrl keeps the selection; a plain click on nothing clears.
    if hit.is_some() || op == SelectOp::Replace {
        select_pick(&mut doc.selection, hit, op);
    }
    if let Some(mut mode) = world.get_resource_mut::<ModelingMode>() {
        mode.picks += 1;
    }
    Ok(hit)
}

// ---------------------------------------------------------------------------------------------
// Tools

fn face_normal_sum(mesh: &EditMesh, faces: impl IntoIterator<Item = u32>) -> [f32; 3] {
    let mut sum = [0.0f32; 3];
    for f in faces {
        let [a, b, c] = mesh.triangles[f as usize].map(|i| mesh.positions[i as usize]);
        let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
        let n = [
            e1[1] * e2[2] - e1[2] * e2[1],
            e1[2] * e2[0] - e1[0] * e2[2],
            e1[0] * e2[1] - e1[1] * e2[0],
        ];
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if len > 0.0 {
            for (acc, c) in sum.iter_mut().zip(n) {
                *acc += c / len;
            }
        }
    }
    sum
}

fn scaled_unit(v: [f32; 3], distance: f32) -> Option<[f32; 3]> {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    (len > 0.0 && len.is_finite()).then(|| v.map(|c| c / len * distance))
}

/// The extrude offset of the viewport tool: the normalized sum of the selected faces' unit
/// normals (ascending face order, `sqrt` only, so equal inputs give equal bits), times
/// `distance`.
///
/// # Errors
///
/// [`codes::BAD_SELECTION`] when the faces are out of range or their normals cancel.
pub fn extrude_offset(mesh: &EditMesh, faces: &[u32], distance: f32) -> Result<[f32; 3], ModelingError> {
    if faces.iter().any(|&f| f as usize >= mesh.triangles.len()) {
        return Err(ModelingError::bad_selection("a selected face is out of range"));
    }
    scaled_unit(face_normal_sum(mesh, faces.iter().copied()), distance)
        .ok_or_else(|| ModelingError::bad_selection("the selected faces have no common normal"))
}

/// The extrude offset of selected boundary edges: their adjacent triangles' normal sum,
/// normalized, times `distance`.
fn edge_extrude_offset(
    mesh: &EditMesh,
    conn: &Connectivity,
    edges: &[(u32, u32)],
    distance: f32,
) -> Option<[f32; 3]> {
    let mut faces = BTreeSet::new();
    for &(a, b) in edges {
        let (wa, wb) = (conn.welded[a as usize], conn.welded[b as usize]);
        for dir in [(wa, wb), (wb, wa)] {
            if let Some(h) = conn.find_edge(dir.0, dir.1) {
                faces.insert(Connectivity::triangle(h));
            }
        }
    }
    scaled_unit(face_normal_sum(mesh, faces), distance)
}

/// Applies the active tool once with its typed value (Enter, the toolbar's Apply, or the tool's
/// key with a selection): Extrude, Bevel or Loop Cut through their kernel op, one undo entry.
/// Gizmo tools and Select do nothing here.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::BAD_SELECTION`] and the kernel's refusals mapped to
/// [`codes`].
pub fn apply_tool(world: &mut World) -> Result<(), ModelingError> {
    let mode = world.get_resource_or_insert_with(ModelingMode::default).clone();
    let result = run_tool(world, mode.tool, &mode.settings);
    if let Some(mut m) = world.get_resource_mut::<ModelingMode>() {
        m.last_error = result.as_ref().err().cloned();
    }
    result
}

fn run_tool(world: &mut World, tool: ModelTool, settings: &ToolSettings) -> Result<(), ModelingError> {
    let hovered_edge = match world.get_resource::<ModelingMode>().and_then(|m| m.hover) {
        Some(ModelPick::Edge(a, b)) => Some((a, b)),
        _ => None,
    };
    let mut doc = world
        .get_resource_mut::<ModelingDocument>()
        .ok_or_else(ModelingError::no_document)?;
    let selection = doc.selection.clone();
    let mesh = doc.mesh_arc();
    let (label, after, mut selection_after) = match tool {
        ModelTool::Extrude => match selection.mode {
            SelectMode::Face if !selection.faces.is_empty() => {
                let faces: Vec<u32> = selection.faces.iter().copied().collect();
                let offset = extrude_offset(&mesh, &faces, settings.extrude_distance)?;
                let after = edit::extrude_faces(&mesh, &faces, offset, None)?;
                (
                    format!("extrude faces ×{}", faces.len()),
                    after,
                    selection.clone(),
                )
            }
            SelectMode::Edge if !selection.edges.is_empty() => {
                let conn = doc.connectivity()?;
                let edges: Vec<(u32, u32)> = selection.edges.iter().copied().collect();
                let offset = edge_extrude_offset(&mesh, &conn, &edges, settings.extrude_distance)
                    .ok_or_else(|| {
                        ModelingError::bad_selection("the selected edges have no common normal")
                    })?;
                let after = edit::extrude_edges(&mesh, &edges, offset, None)?;
                (
                    format!("extrude edges ×{}", edges.len()),
                    after,
                    selection.clone(),
                )
            }
            _ => {
                return Err(ModelingError::bad_selection(
                    "extrude needs selected faces (face mode) or boundary edges (edge mode)",
                ));
            }
        },
        ModelTool::Bevel => {
            if selection.mode != SelectMode::Edge || selection.edges.is_empty() {
                return Err(ModelingError::bad_selection(
                    "bevel needs selected edges (edge mode)",
                ));
            }
            let edges: Vec<(u32, u32)> = selection.edges.iter().copied().collect();
            let after =
                edit::bevel_edges(&mesh, &edges, settings.bevel_width, settings.bevel_segments, None)?;
            let mut sel = selection.clone();
            sel.edges.clear();
            (format!("bevel edges ×{}", edges.len()), after, sel)
        }
        ModelTool::LoopCut => {
            let hint =
                selection.edges.first().copied().or(hovered_edge).ok_or_else(|| {
                    ModelingError::bad_selection("loop cut needs a selected or hovered edge")
                })?;
            return loop_cut_at(world, hint, None, settings.loop_cuts);
        }
        ModelTool::Select | ModelTool::Move | ModelTool::Rotate | ModelTool::Scale => return Ok(()),
    };
    selection_after.retain_valid(&after);
    commit(world, label, after, selection_after);
    Ok(())
}

/// Inserts loop cuts across the ring of `edge` (the Loop Cut tool's click: `t` is the pointer's
/// parameter along the crossed edge for one cut, `None` for evenly spaced cuts).
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`] and the kernel's refusals.
pub fn loop_cut_at(
    world: &mut World,
    edge: (u32, u32),
    t: Option<f32>,
    cuts: u32,
) -> Result<(), ModelingError> {
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(ModelingError::no_document)?;
    let t = if cuts > 1 { None } else { t };
    let (after, report) = edit::loop_cut(doc.mesh(), edge, t, cuts)?;
    let mut selection = doc.selection.clone();
    selection.retain_valid(&after);
    let label = format!(
        "loop cut ×{cuts} ({} edges{})",
        report.cut_edges,
        if report.stopped { ", stopped" } else { "" }
    );
    commit(world, label, after, selection);
    Ok(())
}

/// Deletes the selected faces (face mode) or vertices (vertex mode), one undo entry.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::BAD_SELECTION`] (edge mode or empty) and the kernel's
/// refusals (`empty document`).
pub fn delete_selection(world: &mut World) -> Result<(), ModelingError> {
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(ModelingError::no_document)?;
    let what = match doc.selection.mode {
        SelectMode::Face if !doc.selection.faces.is_empty() => {
            DeleteSelection::Faces(doc.selection.faces.iter().copied().collect())
        }
        SelectMode::Vertex if !doc.selection.vertices.is_empty() => {
            DeleteSelection::Vertices(doc.selection.vertices.iter().copied().collect())
        }
        _ => {
            return Err(ModelingError::bad_selection(
                "delete needs selected faces or vertices",
            ));
        }
    };
    let after = edit::delete(doc.mesh(), &what)?;
    let mut selection = doc.selection.clone();
    selection.clear();
    let label = match &what {
        DeleteSelection::Faces(f) => format!("delete faces ×{}", f.len()),
        DeleteSelection::Vertices(v) => format!("delete vertices ×{}", v.len()),
    };
    commit(world, label, after, selection);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Gizmo

/// The pivot of a vertex set: the mean of its distinct welded positions in ascending vertex
/// order (deterministic).
#[must_use]
pub fn selection_pivot(mesh: &EditMesh, vertices: &[u32]) -> [f32; 3] {
    let mut seen = BTreeSet::new();
    let mut sum = [0.0f32; 3];
    let mut n = 0u32;
    for &v in vertices {
        let Some(p) = mesh.positions.get(v as usize) else {
            continue;
        };
        if seen.insert(p.map(|c| (c + 0.0).to_bits())) {
            for (acc, c) in sum.iter_mut().zip(p) {
                *acc += c;
            }
            n += 1;
        }
    }
    if n == 0 {
        return [0.0; 3];
    }
    sum.map(|c| c / n as f32)
}

/// The row-major 4×4 matrix of a gizmo transform about `pivot`, exactly as the gizmo hands it to
/// `regia_gen::edit::transform_selection` (spec 127 § 5.6): translation as is; rotation
/// `T(pivot) · R · T(−pivot)` with the angle through the deterministic `det::sin_cos`; scale
/// `T(pivot) · S · T(−pivot)`.
#[must_use]
pub fn gizmo_matrix(pivot: [f32; 3], delta: GizmoDelta) -> [f32; 16] {
    let [px, py, pz] = pivot;
    match delta {
        GizmoDelta::Translate([x, y, z]) => [
            1.0, 0.0, 0.0, x, //
            0.0, 1.0, 0.0, y, //
            0.0, 0.0, 1.0, z, //
            0.0, 0.0, 0.0, 1.0,
        ],
        GizmoDelta::Rotate { axis, radians } => {
            let (s, c) = det::sin_cos(radians);
            // Rows of the 3×3 rotation about a world axis (right-handed, counter-clockwise).
            let r: [[f32; 3]; 3] = match axis {
                GizmoAxis::X => [[1.0, 0.0, 0.0], [0.0, c, -s], [0.0, s, c]],
                GizmoAxis::Y => [[c, 0.0, s], [0.0, 1.0, 0.0], [-s, 0.0, c]],
                GizmoAxis::Z => [[c, -s, 0.0], [s, c, 0.0], [0.0, 0.0, 1.0]],
            };
            about_pivot(r, pivot)
        }
        GizmoDelta::Scale([sx, sy, sz]) => [
            sx,
            0.0,
            0.0,
            px - sx * px, //
            0.0,
            sy,
            0.0,
            py - sy * py, //
            0.0,
            0.0,
            sz,
            pz - sz * pz, //
            0.0,
            0.0,
            0.0,
            1.0,
        ],
    }
}

fn about_pivot(r: [[f32; 3]; 3], p: [f32; 3]) -> [f32; 16] {
    let t = |row: [f32; 3], k: usize| p[k] - (row[0] * p[0] + row[1] * p[1] + row[2] * p[2]);
    [
        r[0][0],
        r[0][1],
        r[0][2],
        t(r[0], 0), //
        r[1][0],
        r[1][1],
        r[1][2],
        t(r[1], 1), //
        r[2][0],
        r[2][1],
        r[2][2],
        t(r[2], 2), //
        0.0,
        0.0,
        0.0,
        1.0,
    ]
}

/// Starts a gizmo drag of the selection with the active gizmo tool (Move, Rotate or Scale).
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::BAD_SELECTION`] for an empty selection or a non-gizmo tool.
pub fn begin_drag(world: &mut World) -> Result<(), ModelingError> {
    cancel_drag(world);
    let tool = world.get_resource_or_insert_with(ModelingMode::default).tool;
    if !tool.is_gizmo() {
        return Err(ModelingError::bad_selection("the active tool has no gizmo"));
    }
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(ModelingError::no_document)?;
    let vertices = doc.selection.touched_vertices(doc.mesh());
    if vertices.is_empty() {
        return Err(ModelingError::bad_selection("nothing is selected"));
    }
    let drag = DragState {
        dirty: doc.dirty,
        tool,
        start: doc.mesh_arc(),
        uv_start: doc.uv_data_arc(),
        selection: doc.selection.clone(),
        pivot: selection_pivot(doc.mesh(), &vertices),
        vertices,
        moved: false,
    };
    world.resource_mut::<ModelingMode>().drag = Some(drag);
    Ok(())
}

/// Previews the running drag at `delta`: the document becomes
/// `transform_selection(start, vertices, gizmo_matrix(pivot, delta))` — always from the drag's
/// start, so the result is one kernel call however many frames the drag took.
///
/// # Errors
///
/// [`codes::BAD_SELECTION`] without a drag; the kernel's refusals (the preview keeps its last
/// good state).
pub fn update_drag(world: &mut World, delta: GizmoDelta) -> Result<(), ModelingError> {
    let drag = world
        .get_resource::<ModelingMode>()
        .and_then(|m| m.drag.clone())
        .ok_or_else(|| ModelingError::bad_selection("no drag is running"))?;
    let m = gizmo_matrix(drag.pivot, delta);
    let after = edit::transform_selection(&drag.start, &drag.vertices, m)?;
    if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>() {
        let selection = doc.selection.clone();
        doc.set_state(Arc::new(after), selection);
    }
    invalidate_hover(world);
    if let Some(mut mode) = world.get_resource_mut::<ModelingMode>()
        && let Some(d) = mode.drag.as_mut()
    {
        d.moved = true;
    }
    Ok(())
}

/// Ends the running drag: one undo entry from the drag's start to the current mesh (none when
/// the drag never moved).
pub fn end_drag(world: &mut World) {
    let Some(drag) = world
        .get_resource_mut::<ModelingMode>()
        .and_then(|mut m| m.drag.take())
    else {
        return;
    };
    if !drag.moved {
        return;
    }
    let Some(doc) = world.get_resource::<ModelingDocument>() else {
        return;
    };
    let edit = ModelEdit {
        document: doc.identity,
        before: drag.start,
        after: doc.mesh_arc(),
        uv_before: drag.uv_start,
        uv_after: doc.uv_data_arc(),
        selection_before: drag.selection,
        selection_after: doc.selection.clone(),
        label: format!("{} ×{}", drag.tool.title().to_lowercase(), drag.vertices.len()),
        drag: None,
    };
    push_edit(world, edit);
}

/// Cancels the running drag: the document returns to the drag's start, nothing is recorded.
pub fn cancel_drag(world: &mut World) {
    let Some(drag) = world
        .get_resource_mut::<ModelingMode>()
        .and_then(|mut m| m.drag.take())
    else {
        return;
    };
    if drag.moved
        && let Some(mut doc) = world.get_resource_mut::<ModelingDocument>()
    {
        doc.set_state_with_uv(drag.start, drag.uv_start, drag.selection);
        doc.dirty = drag.dirty;
    }
    invalidate_hover(world);
}

/// The gizmo delta of a pointer drag of `d` logical pixels with the active tool.
#[must_use]
pub fn drag_delta(
    tool: ModelTool,
    axis: Option<GizmoAxis>,
    camera: &EditorCamera,
    d: Vec2,
) -> Option<GizmoDelta> {
    match tool {
        ModelTool::Move => {
            let k = camera.distance * 0.002;
            let right = camera.right();
            let up = right.cross(camera.forward()).normalize_or_zero();
            let mut v = right * (d.x * k) + up * (-d.y * k);
            if let Some(axis) = axis {
                let a = v3(axis.unit());
                v = a * v.dot(a);
            }
            Some(GizmoDelta::Translate([v.x, v.y, v.z]))
        }
        ModelTool::Rotate => Some(GizmoDelta::Rotate {
            axis: axis.unwrap_or(GizmoAxis::Y),
            radians: d.x * 0.01,
        }),
        ModelTool::Scale => {
            let s = (1.0 + d.x * 0.01).max(0.01);
            Some(GizmoDelta::Scale(match axis {
                None => [s; 3],
                Some(a) => a.unit().map(|u| if u == 1.0 { s } else { 1.0 }),
            }))
        }
        _ => None,
    }
}

/// Direction of a keyboard nudge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nudge {
    /// Left arrow.
    Left,
    /// Right arrow.
    Right,
    /// Up arrow.
    Up,
    /// Down arrow.
    Down,
    /// Page Up.
    Raise,
    /// Page Down.
    Lower,
}

/// The gizmo delta of one keyboard nudge with the active tool and settings.
#[must_use]
pub fn nudge_delta(
    tool: ModelTool,
    axis: Option<GizmoAxis>,
    settings: &ToolSettings,
    nudge: Nudge,
) -> Option<GizmoDelta> {
    let sign = match nudge {
        Nudge::Right | Nudge::Up | Nudge::Raise => 1.0,
        Nudge::Left | Nudge::Down | Nudge::Lower => -1.0,
    };
    match tool {
        ModelTool::Move => {
            let step = settings.move_step * sign;
            let v = match (axis, nudge) {
                (Some(a), _) => a.unit().map(|u| u * step),
                (None, Nudge::Left | Nudge::Right) => [step, 0.0, 0.0],
                (None, Nudge::Up | Nudge::Down) => [0.0, 0.0, -step],
                (None, Nudge::Raise | Nudge::Lower) => [0.0, step, 0.0],
            };
            Some(GizmoDelta::Translate(v))
        }
        ModelTool::Rotate => Some(GizmoDelta::Rotate {
            axis: axis.unwrap_or(GizmoAxis::Y),
            radians: settings.rotate_step_deg.to_radians() * sign,
        }),
        ModelTool::Scale => {
            let f = if sign > 0.0 {
                1.0 + settings.scale_step
            } else {
                1.0 / (1.0 + settings.scale_step)
            };
            Some(GizmoDelta::Scale(match axis {
                None => [f; 3],
                Some(a) => a.unit().map(|u| if u == 1.0 { f } else { 1.0 }),
            }))
        }
        _ => None,
    }
}

/// One keyboard nudge of the selection with the active gizmo tool: one undo entry.
///
/// # Errors
///
/// As [`begin_drag`] and [`update_drag`].
pub fn nudge(world: &mut World, nudge: Nudge) -> Result<(), ModelingError> {
    let mode = world.get_resource_or_insert_with(ModelingMode::default).clone();
    let Some(delta) = nudge_delta(mode.tool, mode.axis, &mode.settings, nudge) else {
        return Err(ModelingError::bad_selection("the active tool has no gizmo"));
    };
    begin_drag(world)?;
    if let Err(e) = update_drag(world, delta) {
        cancel_drag(world);
        return Err(e);
    }
    end_drag(world);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Keyboard and pointer input

/// A key the modeling mode handles (the egui adapter maps chords to these).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKey {
    /// `1` / `2` / `3`: a selection mode.
    SelectMode(SelectMode),
    /// `Q` / `W` / `E` / `R` / `Ctrl+E` / `Ctrl+B` / `Ctrl+R`: a tool.
    Tool(ModelTool),
    /// `X` / `Y` / `Z`: toggle the gizmo axis constraint.
    Axis(GizmoAxis),
    /// `]` (`forward`) / `[`; `Shift` extends.
    Step {
        /// Next (`]`) or previous (`[`).
        forward: bool,
        /// Keep the rest of the selection.
        extend: bool,
    },
    /// `Ctrl+A`.
    SelectAll,
    /// `Alt+A`.
    ClearSelection,
    /// `Enter`: apply the active tool with its typed value.
    Apply,
    /// `+` / `-`: the active tool's value up or down.
    Adjust(bool),
    /// `.` / `,`: bevel segments up or down.
    Segments(bool),
    /// Arrows, Page Up / Page Down.
    Nudge(Nudge),
    /// `Delete`.
    Delete,
    /// `Escape`.
    Escape,
}

/// The default chords of the modeling mode, `(Ctrl, Shift, Alt, key, action)`, in the order the
/// adapter consumes them (modified chords before their bare keys).
#[must_use]
pub fn key_bindings() -> Vec<(bool, bool, bool, egui::Key, ModelKey)> {
    use egui::Key as K;
    vec![
        (true, false, false, K::E, ModelKey::Tool(ModelTool::Extrude)),
        (true, false, false, K::B, ModelKey::Tool(ModelTool::Bevel)),
        (true, false, false, K::R, ModelKey::Tool(ModelTool::LoopCut)),
        (true, false, false, K::A, ModelKey::SelectAll),
        (false, false, true, K::A, ModelKey::ClearSelection),
        (
            false,
            true,
            false,
            K::CloseBracket,
            ModelKey::Step {
                forward: true,
                extend: true,
            },
        ),
        (
            false,
            true,
            false,
            K::OpenBracket,
            ModelKey::Step {
                forward: false,
                extend: true,
            },
        ),
        (
            false,
            false,
            false,
            K::CloseBracket,
            ModelKey::Step {
                forward: true,
                extend: false,
            },
        ),
        (
            false,
            false,
            false,
            K::OpenBracket,
            ModelKey::Step {
                forward: false,
                extend: false,
            },
        ),
        (
            false,
            false,
            false,
            K::Num1,
            ModelKey::SelectMode(SelectMode::Vertex),
        ),
        (
            false,
            false,
            false,
            K::Num2,
            ModelKey::SelectMode(SelectMode::Edge),
        ),
        (
            false,
            false,
            false,
            K::Num3,
            ModelKey::SelectMode(SelectMode::Face),
        ),
        (false, false, false, K::Q, ModelKey::Tool(ModelTool::Select)),
        (false, false, false, K::W, ModelKey::Tool(ModelTool::Move)),
        (false, false, false, K::E, ModelKey::Tool(ModelTool::Rotate)),
        (false, false, false, K::R, ModelKey::Tool(ModelTool::Scale)),
        (false, false, false, K::X, ModelKey::Axis(GizmoAxis::X)),
        (false, false, false, K::Y, ModelKey::Axis(GizmoAxis::Y)),
        (false, false, false, K::Z, ModelKey::Axis(GizmoAxis::Z)),
        (false, false, false, K::Enter, ModelKey::Apply),
        (false, false, false, K::Plus, ModelKey::Adjust(true)),
        (false, false, false, K::Equals, ModelKey::Adjust(true)),
        (false, false, false, K::Minus, ModelKey::Adjust(false)),
        (false, false, false, K::Period, ModelKey::Segments(true)),
        (false, false, false, K::Comma, ModelKey::Segments(false)),
        (false, false, false, K::ArrowLeft, ModelKey::Nudge(Nudge::Left)),
        (false, false, false, K::ArrowRight, ModelKey::Nudge(Nudge::Right)),
        (false, false, false, K::ArrowUp, ModelKey::Nudge(Nudge::Up)),
        (false, false, false, K::ArrowDown, ModelKey::Nudge(Nudge::Down)),
        (false, false, false, K::PageUp, ModelKey::Nudge(Nudge::Raise)),
        (false, false, false, K::PageDown, ModelKey::Nudge(Nudge::Lower)),
        (false, false, false, K::Delete, ModelKey::Delete),
        (false, false, false, K::Escape, ModelKey::Escape),
    ]
}

/// Handles one modeling key. Refusals land in [`ModelingMode::last_error`] (the status line);
/// they are not errors of the key itself.
pub fn handle_key(world: &mut World, key: ModelKey) {
    let result = match key {
        ModelKey::SelectMode(m) => {
            set_select_mode(world, m);
            Ok(())
        }
        ModelKey::Tool(t) => {
            set_tool(world, t);
            Ok(())
        }
        ModelKey::Axis(a) => {
            let mut mode = world.get_resource_or_insert_with(ModelingMode::default);
            mode.axis = if mode.axis == Some(a) { None } else { Some(a) };
            Ok(())
        }
        ModelKey::Step { forward, extend } => select_step(world, forward, extend),
        ModelKey::SelectAll => select_all(world),
        ModelKey::ClearSelection => {
            if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>() {
                doc.selection.clear();
            }
            Ok(())
        }
        ModelKey::Apply => apply_tool(world),
        ModelKey::Adjust(up) => {
            adjust_value(&mut world.get_resource_or_insert_with(ModelingMode::default), up);
            Ok(())
        }
        ModelKey::Segments(up) => {
            let mut mode = world.get_resource_or_insert_with(ModelingMode::default);
            let s = &mut mode.settings.bevel_segments;
            *s = if up {
                (*s + 1).min(edit::MAX_BEVEL_SEGMENTS)
            } else {
                s.saturating_sub(1).max(1)
            };
            Ok(())
        }
        ModelKey::Nudge(n) => nudge(world, n),
        ModelKey::Delete => delete_selection(world),
        ModelKey::Escape => {
            if world
                .get_resource::<ModelingMode>()
                .is_some_and(ModelingMode::dragging)
            {
                cancel_drag(world);
                // The held button does not start the drag again.
                world.resource_mut::<ModelingMode>().press = None;
            } else {
                set_tool(world, ModelTool::Select);
            }
            Ok(())
        }
    };
    let mut mode = world.get_resource_or_insert_with(ModelingMode::default);
    mode.last_error = result.err();
}

fn adjust_value(mode: &mut ModelingMode, up: bool) {
    let s = &mut mode.settings;
    match mode.tool {
        ModelTool::Extrude => s.extrude_distance += if up { 0.05 } else { -0.05 },
        ModelTool::Bevel => {
            s.bevel_width = if up {
                s.bevel_width * 1.25
            } else {
                (s.bevel_width / 1.25).max(0.001)
            };
        }
        ModelTool::LoopCut => {
            s.loop_cuts = if up {
                (s.loop_cuts + 1).min(edit::MAX_LOOP_CUTS)
            } else {
                s.loop_cuts.saturating_sub(1).max(1)
            };
        }
        ModelTool::Move => s.move_step = if up { s.move_step * 2.0 } else { s.move_step * 0.5 },
        ModelTool::Rotate => {
            s.rotate_step_deg = if up {
                (s.rotate_step_deg * 2.0).min(180.0)
            } else {
                s.rotate_step_deg * 0.5
            };
        }
        ModelTool::Scale => {
            s.scale_step = if up {
                s.scale_step * 2.0
            } else {
                s.scale_step * 0.5
            }
        }
        ModelTool::Select => {}
    }
}

/// One frame of pointer state over a modeling pane (logical pixels, relative to the pane).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PointerInput {
    /// The pointer position, when over the pane.
    pub pos: Option<Vec2>,
    /// The primary button went down this frame.
    pub pressed: bool,
    /// The primary button is down.
    pub down: bool,
    /// The primary button went up this frame.
    pub released: bool,
    /// Shift is held (a click extends).
    pub shift: bool,
    /// Ctrl (Cmd) is held (a click removes).
    pub ctrl: bool,
    /// Alt is held (the camera's orbit chord: the modeling mode leaves the pointer alone).
    pub alt: bool,
}

/// Handles one frame of pointer input over a pane: hover on pointer moves, click to select (or
/// to place a loop cut with the Loop Cut tool), drag with the gizmo tools. Returns whether the
/// mode owns the pointer this frame (box select and entity picking stand aside).
pub fn handle_pointer(world: &mut World, camera: &EditorCamera, size: Vec2, input: PointerInput) -> bool {
    if !is_live(world) {
        return false;
    }
    if input.alt {
        cancel_drag(world);
        let mut mode = world.resource_mut::<ModelingMode>();
        mode.press = None;
        mode.press_pane = None;
        return false;
    }
    let mode = world.resource::<ModelingMode>().clone();
    // Hover: only when the pointer moved (pointer events only, spec 127 § 8).
    if input.pos != mode.last_pointer {
        let radius = pick_radius_of(world);
        let hover = input.pos.and_then(|pos| {
            let mut doc = world.resource_mut::<ModelingDocument>();
            let conn = doc.connectivity().ok()?;
            let select = if mode.tool == ModelTool::LoopCut {
                SelectMode::Edge
            } else {
                doc.selection.mode
            };
            pick(&doc.mesh, &conn, select, camera, pos, size, radius)
        });
        let mut m = world.resource_mut::<ModelingMode>();
        m.hover = hover;
        m.last_pointer = input.pos;
        if input.pos.is_some() {
            m.picks += 1;
        }
    }
    let mut owns = false;
    if input.pressed
        && let Some(pos) = input.pos
    {
        world.resource_mut::<ModelingMode>().press = Some(pos);
        owns = true;
    }
    let press = world.resource::<ModelingMode>().press;
    if let (Some(start), Some(pos), true) = (press, input.pos, input.down) {
        owns = true;
        let d = pos - start;
        let dragging = world.resource::<ModelingMode>().dragging();
        if !dragging
            && d.length() > DRAG_THRESHOLD_PX
            && mode.tool.is_gizmo()
            && let Err(e) = begin_drag(world)
        {
            world.resource_mut::<ModelingMode>().last_error = Some(e);
        }
        if world.resource::<ModelingMode>().dragging()
            && let Some(delta) = drag_delta(mode.tool, mode.axis, camera, d)
            && let Err(e) = update_drag(world, delta)
        {
            world.resource_mut::<ModelingMode>().last_error = Some(e);
        }
    }
    if input.released && press.is_some() {
        owns = true;
        world.resource_mut::<ModelingMode>().press = None;
        if world.resource::<ModelingMode>().dragging() {
            end_drag(world);
        } else if let Some(pos) = input.pos {
            let op = if input.ctrl {
                SelectOp::Remove
            } else if input.shift {
                SelectOp::Add
            } else {
                SelectOp::Replace
            };
            let result = if mode.tool == ModelTool::LoopCut {
                loop_cut_click(world, camera, pos, size)
            } else {
                click(world, camera, pos, size, op).map(|_| ())
            };
            world.resource_mut::<ModelingMode>().last_error = result.err();
        }
    }
    owns
}

/// The Loop Cut tool's click: the edge under the pointer and the pointer's parameter along it.
fn loop_cut_click(
    world: &mut World,
    camera: &EditorCamera,
    pos: Vec2,
    size: Vec2,
) -> Result<(), ModelingError> {
    let radius = pick_radius_of(world);
    let cuts = world.resource::<ModelingMode>().settings.loop_cuts;
    let mut doc = world
        .get_resource_mut::<ModelingDocument>()
        .ok_or_else(ModelingError::no_document)?;
    let conn = doc.connectivity()?;
    let Some(ModelPick::Edge(a, b)) = pick(&doc.mesh, &conn, SelectMode::Edge, camera, pos, size, radius)
    else {
        return Err(ModelingError::bad_selection("no edge under the pointer"));
    };
    let (pa, pb) = (
        v3(doc.mesh.positions[a as usize]),
        v3(doc.mesh.positions[b as usize]),
    );
    let t = match (
        project_to_screen(camera, pa, size),
        project_to_screen(camera, pb, size),
    ) {
        (Some(sa), Some(sb)) => object_edge_parameter(camera, size, pa, pb, segment_distance2(pos, sa, sb).1),
        _ => 0.5,
    };
    loop_cut_at(world, (a, b), Some(t.clamp(0.02, 0.98)), cuts)
}

/// Counts one frame of per-frame modeling work (input, overlay or preview) when the mode is live;
/// returns whether it is.
fn tick(world: &mut World) -> bool {
    if !is_live(world) {
        return false;
    }
    world.resource_mut::<ModelingMode>().frame_work += 1;
    true
}

// ---------------------------------------------------------------------------------------------
// Preview

/// The flat-shaded preview mesh of the open document (spec 127 § 9): rebuilt only when the
/// document mesh, active UV channel or checker tile scale changed, else the cached one. `None`
/// while the mode is off or no document is open. Returns `(mesh key, mesh)`; the key changes on
/// edits, UV channel switches and document replacement.
pub fn preview_mesh(world: &mut World) -> Option<(u64, PreviewMesh)> {
    if !is_live(world) {
        return None;
    }
    if let Some(preview) = crate::model_subdivision::viewport_preview(world) {
        return Some(preview);
    }
    let revision = world.resource::<ModelingDocument>().preview_token;
    let (uv_channel, uv_scale) = crate::uv_editor::preview_uv_settings(world);
    let cache_key = (revision, uv_channel, uv_scale.to_bits());
    let mesh_key = MODEL_PREVIEW_MESH_KEY
        ^ revision
        ^ ((uv_channel as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
        ^ u64::from(uv_scale.to_bits()).rotate_left(17);
    if let Some((cached, mesh)) = &world.resource::<ModelingMode>().preview
        && *cached == cache_key
    {
        return Some((mesh_key, Arc::clone(mesh)));
    }
    let _span = tracing::debug_span!("regia_editor::model_preview").entered();
    let doc = world.resource::<ModelingDocument>();
    let uvs = doc.uv_channel(uv_channel).unwrap_or(&[]);
    let mesh = build_preview(doc.mesh(), uvs, uv_scale);
    let mut mode = world.resource_mut::<ModelingMode>();
    mode.preview_rebuilds += 1;
    mode.preview = Some((cache_key, Arc::clone(&mesh)));
    Some((mesh_key, mesh))
}

/// Flat normals, one vertex per triangle corner, using `uvs` (the active UV channel) scaled by
/// `uv_scale`.
fn build_preview(mesh: &EditMesh, uvs: &[[f32; 2]], uv_scale: f32) -> PreviewMesh {
    let mut vertices = Vec::with_capacity(mesh.triangles.len() * 3);
    for tri in &mesh.triangles {
        let [a, b, c] = tri.map(|i| v3(mesh.positions[i as usize]));
        let n = (b - a).cross(c - a).normalize_or_zero();
        for &i in tri {
            let raw = uvs.get(i as usize).copied().unwrap_or([0.0; 2]);
            let uv = [raw[0] * uv_scale, raw[1] * uv_scale];
            vertices.push(LabVertex::from_pos_normal_uv(
                mesh.positions[i as usize],
                [n.x, n.y, n.z],
                uv,
            ));
        }
    }
    let indices = (0..vertices.len() as u32).collect();
    Arc::new((vertices, indices))
}

// ---------------------------------------------------------------------------------------------
// egui adapter (viewport panes)

/// Runs the modeling keys and pointer for one perspective pane. Returns whether the mode owns
/// the pointer (the viewport then skips box select and entity picking). Keys run once per egui
/// frame, over the hovered or focused pane, and are consumed so the viewport's own letters
/// (gizmo modes, view presets) stand aside while modeling.
pub fn viewport_input(
    ui: &egui::Ui,
    world: &mut World,
    response: &egui::Response,
    camera: &EditorCamera,
    size: Vec2,
) -> bool {
    if !tick(world) {
        return false;
    }
    let _span = tracing::trace_span!("regia_editor::model_input").entered();
    let frame = ui.ctx().cumulative_frame_nr();
    let keyboard_free = !ui.ctx().egui_wants_keyboard_input() || response.has_focus();
    let here = response.hovered() || response.has_focus();
    let keys_now = here && keyboard_free && {
        let mut mode = world.resource_mut::<ModelingMode>();
        mode.key_frame.replace(frame) != Some(frame)
    };
    if keys_now {
        let mut keys = Vec::new();
        ui.input_mut(|i| {
            for (ctrl, shift, alt, key, action) in key_bindings() {
                // Exact modifiers (egui's logical match ignores extra Shift and Alt, which would
                // take the viewport's Alt+digit view modes); `+` is Shift+`=` on many layouts.
                let any_shift = matches!(key, egui::Key::Plus | egui::Key::Equals | egui::Key::Minus);
                if i.modifiers.alt != alt || (!any_shift && i.modifiers.shift != shift) {
                    continue;
                }
                let shift = shift || (any_shift && i.modifiers.shift);
                let mods = egui::Modifiers {
                    alt,
                    shift,
                    command: ctrl,
                    ctrl: ctrl && !cfg!(target_os = "macos"),
                    mac_cmd: ctrl && cfg!(target_os = "macos"),
                };
                if i.consume_key(mods, key) {
                    keys.push(action);
                }
            }
        });
        for key in keys {
            handle_key(world, key);
        }
    }
    // Read the response before taking the input lock: `hover_pos` takes it too (a re-entrant
    // read under egui's lock deadlocks).
    let pos = response
        .hover_pos()
        .map(|p| p - response.rect.left_top())
        .map(|d| Vec2::new(d.x, d.y));
    let hovered = response.hovered();
    let input = ui.input(|i| PointerInput {
        pos,
        pressed: i.pointer.primary_pressed() && hovered,
        down: i.pointer.primary_down(),
        released: i.pointer.primary_released(),
        shift: i.modifiers.shift,
        ctrl: i.modifiers.command,
        alt: i.modifiers.alt,
    });
    let pane = response.id;
    if input.pressed && !input.alt {
        world.resource_mut::<ModelingMode>().press_pane = Some(pane);
    }
    let owner = world.resource::<ModelingMode>().press_pane;
    let owns = if owner.is_none() || owner == Some(pane) {
        let owns = handle_pointer(world, camera, size, input);
        if input.released || !input.down {
            world.resource_mut::<ModelingMode>().press_pane = None;
        }
        owns
    } else {
        false
    };
    toolbar(ui, world, response.rect, frame);
    owns
}

/// The tool strip at the pane's top-left corner: modes, tools, the active tool's typed value
/// (keyboard-reachable drag fields, Tab order) and the status line.
fn toolbar(ui: &egui::Ui, world: &mut World, rect: egui::Rect, frame: u64) {
    let tokens = crate::theme::tokens(world).clone();
    let mut mode = world.resource::<ModelingMode>().clone();
    let (select, revision, counts) = {
        let doc = world.resource::<ModelingDocument>();
        (
            doc.selection.mode,
            doc.revision(),
            (
                doc.mesh().positions.len(),
                doc.mesh().triangles.len(),
                doc.selection.len(),
            ),
        )
    };
    let mut actions: Vec<ModelKey> = Vec::new();
    let mut settings = mode.settings;
    let mut form = world
        .get_resource_or_insert_with(crate::modeling_export::ModelExportForm::default)
        .clone();
    let linked = crate::modeling_export::linked_entity(world).is_some();
    let exporting = crate::modeling_export::is_exporting(world);
    let mut export_clicked = false;
    egui::Area::new(egui::Id::new((
        "regia_modeling_toolbar",
        rect.min.x as i32,
        rect.min.y as i32,
    )))
    .fixed_pos(rect.left_top() + egui::vec2(8.0, 30.0))
    .order(egui::Order::Foreground)
    .show(ui.ctx(), |ui| {
        egui::Frame::popup(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                for m in SelectMode::ALL {
                    if ui.selectable_label(select == m, m.id()).clicked() {
                        actions.push(ModelKey::SelectMode(m));
                    }
                }
                ui.separator();
                for t in ModelTool::ALL {
                    let label = ui
                        .selectable_label(mode.tool == t, t.title())
                        .on_hover_text(t.key_label());
                    if label.clicked() {
                        actions.push(ModelKey::Tool(t));
                    }
                }
            });
            ui.horizontal(|ui| {
                match mode.tool {
                    ModelTool::Extrude => {
                        ui.label(tr!("ed-modeling-distance", "Distance"));
                        ui.add(
                            egui::DragValue::new(&mut settings.extrude_distance)
                                .speed(0.01)
                                .suffix(" m"),
                        );
                    }
                    ModelTool::Bevel => {
                        ui.label(tr!("ed-modeling-width", "Width"));
                        ui.add(
                            egui::DragValue::new(&mut settings.bevel_width)
                                .speed(0.005)
                                .range(0.0001..=100.0)
                                .suffix(" m"),
                        );
                        ui.label(tr!("ed-modeling-segments", "Segments"));
                        ui.add(
                            egui::DragValue::new(&mut settings.bevel_segments)
                                .range(1..=edit::MAX_BEVEL_SEGMENTS),
                        );
                    }
                    ModelTool::LoopCut => {
                        ui.label(tr!("ed-modeling-cuts", "Cuts"));
                        ui.add(egui::DragValue::new(&mut settings.loop_cuts).range(1..=edit::MAX_LOOP_CUTS));
                    }
                    ModelTool::Move => {
                        ui.label(tr!("ed-modeling-move-step", "Step"));
                        ui.add(
                            egui::DragValue::new(&mut settings.move_step)
                                .speed(0.01)
                                .range(0.0001..=100.0),
                        );
                    }
                    ModelTool::Rotate => {
                        ui.label(tr!("ed-modeling-rotate-step", "Step"));
                        ui.add(
                            egui::DragValue::new(&mut settings.rotate_step_deg)
                                .range(0.1..=180.0)
                                .suffix("°"),
                        );
                    }
                    ModelTool::Scale => {
                        ui.label(tr!("ed-modeling-scale-step", "Step"));
                        ui.add(
                            egui::DragValue::new(&mut settings.scale_step)
                                .speed(0.01)
                                .range(0.001..=10.0),
                        );
                    }
                    ModelTool::Select => {}
                }
                if matches!(
                    mode.tool,
                    ModelTool::Extrude | ModelTool::Bevel | ModelTool::LoopCut
                ) && ui
                    .button(tr!("ed-modeling-apply", "Apply"))
                    .on_hover_text(tr!("ed-modeling-apply-key", "Enter"))
                    .clicked()
                {
                    actions.push(ModelKey::Apply);
                }
                // On this row, which is empty for the select tool, the menu adds no height: the strip
                // must leave the mesh clickable in a small pane.
                crate::geometry_processing::menu(world, ui);
            });
            crate::model_subdivision::toolbar(ui, world);
            export_clicked = export_row(ui, &mut form, linked, exporting);
            match &form.message {
                Some(Ok(job)) => {
                    ui.label(tr!("ed-modeling-export-started", "Export started ({ $job })", job = job.as_str()));
                }
                Some(Err(message)) => {
                    ui.colored_label(tokens.accents.error_text, message.as_str());
                }
                None => {}
            }
            let axis = mode.axis.map_or("view", |a| match a {
                GizmoAxis::X => "X",
                GizmoAxis::Y => "Y",
                GizmoAxis::Z => "Z",
            });
            ui.label(tr!(
                "ed-modeling-status",
                "{ $vertices } V · { $triangles } T · { $selected } selected · rev { $revision } · axis { $axis }",
                vertices = counts.0,
                triangles = counts.1,
                selected = counts.2,
                revision = revision,
                axis = axis
            ));
            if let Some(err) = &mode.last_error {
                ui.colored_label(tokens.accents.error_text, err.to_string());
            }
        });
    });
    mode.settings = settings;
    world.resource_mut::<ModelingMode>().settings = mode.settings;
    *world.resource_mut::<crate::modeling_export::ModelExportForm>() = form;
    // Clicks act once per egui frame (the UI pass may run twice).
    if !actions.is_empty() || export_clicked {
        let first = {
            let mut m = world.resource_mut::<ModelingMode>();
            m.action_frame.replace(frame) != Some(frame)
        };
        if first {
            for a in actions {
                handle_key(world, a);
            }
            if export_clicked {
                // The refusal is recorded on the form and shown under the row.
                let _ = crate::modeling_export::export_from_form(world);
            }
        }
    }
}

/// The tool strip's export row (`editor.model_export`'s parameters, keyboard-reachable in Tab
/// order): the output path, the Collider and Replace linked mesh toggles, and Export. Replace is
/// enabled only with a linked entity, Export only while no export runs. Returns whether Export
/// was clicked.
fn export_row(
    ui: &mut egui::Ui,
    form: &mut crate::modeling_export::ModelExportForm,
    linked: bool,
    exporting: bool,
) -> bool {
    if !linked {
        form.replace_entity = false;
    }
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-modeling-export-path", "Export to"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut form.out)
                .hint_text(tr!("ed-modeling-export-path-hint", "assets/models/<new>.glb")),
        )
        .labelled_by(label.id);
        ui.checkbox(&mut form.collider, tr!("ed-modeling-export-collider", "Collider"));
        ui.add_enabled(
            linked,
            egui::Checkbox::new(
                &mut form.replace_entity,
                tr!("ed-modeling-export-replace", "Replace linked mesh"),
            ),
        )
        .on_disabled_hover_text(tr!(
            "ed-modeling-export-replace-none",
            "Open the document from an entity to replace its mesh"
        ));
        ui.add_enabled(!exporting, egui::Button::new(tr!("ed-modeling-export", "Export")))
            .on_disabled_hover_text(tr!("ed-modeling-export-busy", "An export is running"))
            .clicked()
    })
    .inner
}

/// Paints the document's wireframe and the selection over a perspective pane in theme tokens:
/// selected vertices as accent dots, selected edges as accent lines, selected faces as a
/// translucent accent fill, the hovered element in the active accent, the gizmo pivot.
pub fn paint_overlay(ui: &egui::Ui, world: &World, camera: &EditorCamera, rect: egui::Rect) {
    if !is_live(world) {
        return;
    }
    let _span = tracing::trace_span!("regia_editor::model_overlay").entered();
    let tokens = crate::theme::tokens(world);
    let (doc, mode) = (
        world.resource::<ModelingDocument>(),
        world.resource::<ModelingMode>(),
    );
    let mesh = doc.mesh();
    let size = Vec2::new(rect.width(), rect.height());
    let to_screen = |i: u32| {
        mesh.positions
            .get(i as usize)
            .and_then(|p| project_to_screen(camera, v3(*p), size))
            .map(|s| rect.left_top() + egui::vec2(s.x, s.y))
    };
    let painter = ui.painter_at(rect);
    let wire = egui::Stroke::new(1.0, tokens.overlay.selection_outline.gamma_multiply(0.5));
    let select = tokens.accents.select;
    let active = tokens.accents.active;
    let fill = select.gamma_multiply(0.35);
    for (t, tri) in mesh.triangles.iter().enumerate() {
        let Some(pts) = tri.iter().map(|&i| to_screen(i)).collect::<Option<Vec<_>>>() else {
            continue;
        };
        let face = t as u32;
        if doc.selection.faces.contains(&face) && doc.selection.mode == SelectMode::Face {
            painter.add(egui::Shape::convex_polygon(pts.clone(), fill, egui::Stroke::NONE));
        }
        if mode.hover == Some(ModelPick::Face(face)) {
            painter.add(egui::Shape::convex_polygon(
                pts.clone(),
                active.gamma_multiply(0.25),
                egui::Stroke::NONE,
            ));
        }
        for k in 0..3 {
            painter.line_segment([pts[k], pts[(k + 1) % 3]], wire);
        }
    }
    if doc.selection.mode == SelectMode::Edge {
        for &(a, b) in &doc.selection.edges {
            if let (Some(pa), Some(pb)) = (to_screen(a), to_screen(b)) {
                painter.line_segment([pa, pb], egui::Stroke::new(3.0, select));
            }
        }
    }
    if world
        .get_resource::<crate::uv_editor::UvEditorState>()
        .is_some_and(|uv| uv.view.show_seams)
    {
        let seam_stroke = egui::Stroke::new(2.5, tokens.accents.unsaved);
        for &(a, b) in doc.uv_seams() {
            if let (Some(pa), Some(pb)) = (to_screen(a), to_screen(b)) {
                painter.line_segment([pa, pb], seam_stroke);
            }
        }
    }
    if let Some(ModelPick::Edge(a, b)) = mode.hover
        && let (Some(pa), Some(pb)) = (to_screen(a), to_screen(b))
    {
        painter.line_segment([pa, pb], egui::Stroke::new(3.0, active));
    }
    if doc.selection.mode == SelectMode::Vertex {
        for &v in &doc.selection.vertices {
            if let Some(p) = to_screen(v) {
                painter.circle_filled(p, 4.0, select);
            }
        }
    }
    if let Some(ModelPick::Vertex(v)) = mode.hover
        && let Some(p) = to_screen(v)
    {
        painter.circle_stroke(p, 6.0, egui::Stroke::new(2.0, active));
    }
    if mode.tool.is_gizmo() {
        let vertices = doc.selection.touched_vertices(mesh);
        if !vertices.is_empty() {
            let pivot = selection_pivot(mesh, &vertices);
            if let Some(s) = project_to_screen(camera, v3(pivot), size) {
                painter.circle_stroke(
                    rect.left_top() + egui::vec2(s.x, s.y),
                    7.0,
                    egui::Stroke::new(2.0, active),
                );
            }
        }
    }
}

/// Frame bookkeeping for the shell (no egui): counts the frame's work while the mode is live and
/// keeps the preview current. Does nothing while the mode is off or no document is open.
pub fn frame_effects(world: &mut World) {
    crate::uv_editor::poll_async_unwrap(world);
    if !tick(world) {
        return;
    }
    let _ = preview_mesh(world);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modeling_mesh_edit_does_not_repick_a_stationary_pointer() {
        let mut world = box_world();
        let input = PointerInput {
            pos: Some(pixel_of(&camera(), Vec3::ZERO)),
            ..PointerInput::default()
        };
        handle_pointer(&mut world, &camera(), SIZE, input);
        assert!(world.resource::<ModelingMode>().hover.is_some());
        let picks = world.resource::<ModelingMode>().picks;
        select_all(&mut world).expect("selection");
        set_tool(&mut world, ModelTool::Move);
        nudge(&mut world, Nudge::Right).expect("edit");
        assert_eq!(world.resource::<ModelingMode>().hover, None);
        for _ in 0..3 {
            handle_pointer(&mut world, &camera(), SIZE, input);
        }
        assert_eq!(world.resource::<ModelingMode>().picks, picks);
        assert_eq!(world.resource::<ModelingMode>().hover, None);
    }

    #[test]
    fn modeling_cancel_on_tool_or_mode_switch_restores_dirty_and_mesh() {
        for dirty in [false, true] {
            for leave_mode in [false, true] {
                let mut world = box_world();
                select_all(&mut world).expect("selection");
                set_tool(&mut world, ModelTool::Move);
                if dirty {
                    nudge(&mut world, Nudge::Right).expect("edit");
                }
                let before = doc(&world).mesh().clone();
                begin_drag(&mut world).expect("drag");
                update_drag(&mut world, GizmoDelta::Translate([2.0, 0.0, 0.0])).expect("preview");
                if leave_mode {
                    set_active(&mut world, false);
                } else {
                    set_tool(&mut world, ModelTool::Rotate);
                }
                assert_eq!(doc(&world).mesh(), &before);
                assert_eq!(doc(&world).dirty(), dirty);
                assert!(!world.resource::<ModelingMode>().dragging());
            }
        }
    }

    #[test]
    fn modeling_mesh_changes_invalidate_stationary_hover_including_history() {
        let mut world = box_world();
        select_all(&mut world).expect("selection");
        set_tool(&mut world, ModelTool::Move);
        let stale = Some(ModelPick::Vertex(0));
        world.resource_mut::<ModelingMode>().hover = stale;
        nudge(&mut world, Nudge::Right).expect("edit");
        assert_eq!(world.resource::<ModelingMode>().hover, None);
        world.resource_mut::<ModelingMode>().hover = stale;
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(world.resource::<ModelingMode>().hover, None);
        world.resource_mut::<ModelingMode>().hover = stale;
        assert!(crate::command::redo_world(&mut world));
        assert_eq!(world.resource::<ModelingMode>().hover, None);
    }

    #[test]
    fn modeling_perspective_edge_parameter_round_trips_in_both_directions() {
        let cam = camera();
        let (a, b) = (Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
        for (a, b) in [(a, b), (b, a)] {
            for t in [0.0, 0.1, 0.25, 0.5, 0.9, 1.0] {
                let p = pixel_of(&cam, a.lerp(b, t));
                let screen_t = segment_distance2(p, pixel_of(&cam, a), pixel_of(&cam, b)).1;
                let actual = object_edge_parameter(&cam, SIZE, a, b, screen_t);
                assert!((actual - t).abs() < 1e-5, "{actual} != {t}");
            }
        }
    }

    #[test]
    fn modeling_open_preserves_unrelated_level_history() {
        #[derive(Resource)]
        struct LevelValue(bool);
        struct LevelEdit;
        impl EditorCommand for LevelEdit {
            fn apply(&mut self, world: &mut World) {
                world.resource_mut::<LevelValue>().0 = true;
            }
            fn revert(&mut self, world: &mut World) {
                world.resource_mut::<LevelValue>().0 = false;
            }
            fn merge(&mut self, _: &dyn EditorCommand) -> bool {
                false
            }
            fn description(&self) -> String {
                "level edit".into()
            }
        }
        let mut world = box_world();
        world.insert_resource(LevelValue(true));
        world
            .get_resource_or_insert_with(UndoStack::new)
            .push(Box::new(LevelEdit));
        select_all(&mut world).expect("selection");
        set_tool(&mut world, ModelTool::Move);
        nudge(&mut world, Nudge::Right).expect("model edit");
        let replacement = ModelingDocument::seed(PrimitiveShape::Box, [4.0; 3]).expect("box");
        open_document(&mut world, replacement);
        let expected = doc(&world).mesh().clone();
        assert!(crate::command::undo_world(&mut world)); // stale model edit is inert
        assert!(world.resource::<LevelValue>().0);
        assert!(crate::command::undo_world(&mut world)); // level edit still exists
        assert!(!world.resource::<LevelValue>().0);
        assert!(crate::command::redo_world(&mut world));
        assert!(world.resource::<LevelValue>().0);
        assert!(crate::command::redo_world(&mut world)); // stale model redo is inert
        assert_eq!(doc(&world).mesh(), &expected);
        assert!(!doc(&world).dirty());
    }

    #[test]
    fn modeling_review_alt_release_does_not_strand_a_running_drag() {
        let mut world = box_world();
        select_all(&mut world).expect("select faces");
        set_tool(&mut world, ModelTool::Move);
        let from = pixel_of(&camera(), Vec3::ZERO);
        let mut input = PointerInput {
            pos: Some(from),
            pressed: true,
            down: true,
            ..PointerInput::default()
        };
        handle_pointer(&mut world, &camera(), SIZE, input);
        input.pressed = false;
        input.pos = Some(from + Vec2::new(20.0, 0.0));
        handle_pointer(&mut world, &camera(), SIZE, input);
        assert!(world.resource::<ModelingMode>().dragging());
        // Alt may hand navigation to the camera, but releasing the mouse must still finish
        // or cancel the existing modeling interaction.
        input.alt = true;
        input.down = false;
        input.released = true;
        handle_pointer(&mut world, &camera(), SIZE, input);
        input.alt = false;
        input.released = false;
        handle_pointer(&mut world, &camera(), SIZE, input);
        assert!(
            !world.resource::<ModelingMode>().dragging(),
            "a release while Alt is held must not leave an uncommitted drag running"
        );
        assert!(world.resource::<ModelingMode>().press.is_none());
    }

    #[test]
    fn modeling_review_loop_cut_click_uses_perspective_correct_edge_parameter() {
        let mut world = box_world();
        let cam = camera();
        let mesh = doc(&world).mesh().clone();
        let conn = edit::connectivity(&mesh).expect("connectivity");
        let t = 0.25;
        // Find a visible traversable box edge whose endpoints have different camera depths.
        // Project an actual 3D quarter-point; its screen-space parameter is not one quarter.
        let (edge, pixel, expected) = edge_list(&mesh, &conn)
            .into_iter()
            .find_map(|(a, b)| {
                let pa = v3(mesh.positions[a as usize]);
                let pb = v3(mesh.positions[b as usize]);
                let pixel = pixel_of(&cam, pa.lerp(pb, t));
                let screen_t = segment_distance2(pixel, pixel_of(&cam, pa), pixel_of(&cam, pb)).1;
                if (screen_t - t).abs() < 0.01
                    || pick(&mesh, &conn, SelectMode::Edge, &cam, pixel, SIZE, PICK_RADIUS_PX)
                        != Some(ModelPick::Edge(a, b))
                {
                    return None;
                }
                let (expected, _) = edit::loop_cut(&mesh, (a, b), Some(t), 1).ok()?;
                Some(((a, b), pixel, expected))
            })
            .expect("a visible box ring edge with perspective foreshortening");
        set_tool(&mut world, ModelTool::LoopCut);
        loop_cut_click(&mut world, &cam, pixel, SIZE).expect("click loop cut");
        let actual = doc(&world).mesh();
        assert_eq!(actual.triangles, expected.triangles);
        assert_eq!(actual.positions.len(), expected.positions.len());
        for (actual, expected) in actual.positions.iter().zip(&expected.positions) {
            assert!(
                (v3(*actual) - v3(*expected)).length() < 0.00001,
                "clicking the projected quarter-point of {edge:?} must cut at the 3D quarter-point; \
                 actual {actual:?}, expected {expected:?}"
            );
        }
    }

    #[test]
    fn modeling_review_cancel_drag_preserves_saved_dirty_state() {
        for initially_dirty in [false, true] {
            let mut world = box_world();
            select_all(&mut world).expect("select faces");
            set_tool(&mut world, ModelTool::Move);
            if initially_dirty {
                nudge(&mut world, Nudge::Right).expect("initial edit");
            }
            let before = doc(&world).mesh().clone();
            let depth = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
            begin_drag(&mut world).expect("drag");
            update_drag(&mut world, GizmoDelta::Translate([1.0, 0.0, 0.0])).expect("preview");
            handle_key(&mut world, ModelKey::Escape);
            assert_eq!(doc(&world).mesh(), &before);
            assert_eq!(
                world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth),
                depth
            );
            assert_eq!(
                doc(&world).dirty(),
                initially_dirty,
                "canceling a preview must restore the dirty state from before the drag"
            );
        }
    }

    #[test]
    fn modeling_review_delete_hovered_vertex_then_paint_is_safe() {
        let mut world = box_world();
        let mesh = EditMesh {
            positions: vec![
                [-2.0, 0.0, 0.0],
                [-1.0, 1.0, 0.0],
                [-1.0, 0.0, 0.0],
                [1.0, 0.0, 0.0],
                [2.0, 0.0, 0.0],
                [1.0, 1.0, 0.0],
            ],
            triangles: vec![[0, 1, 2], [3, 4, 5]],
            materials: vec![0, 0],
            ..EditMesh::default()
        };
        let file = ModelingDocumentFile::new(
            regia_asset_pipeline::modeling_document::ModelSeed::Empty,
            None,
            mesh,
        );
        open_document(
            &mut world,
            ModelingDocument::from_file(file).expect("two triangles"),
        );
        set_select_mode(&mut world, SelectMode::Vertex);
        let last = 5;
        let pixel = pixel_of(&camera(), v3(doc(&world).mesh().positions[last as usize]));
        click_at(&mut world, &camera(), pixel);
        assert_eq!(
            world.resource::<ModelingMode>().hover,
            Some(ModelPick::Vertex(last))
        );
        assert_eq!(doc(&world).selection.vertices, [last].into());
        handle_key(&mut world, ModelKey::Delete);
        assert!(world.resource::<ModelingMode>().last_error.is_none());
        assert!(doc(&world).mesh().positions.len() <= last as usize);
        // A stationary pointer does not refresh hover. The next viewport pass must still paint
        // safely after Delete has compacted and renumbered the vertices.
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                paint_overlay(ui, &world, &camera(), ui.max_rect());
            });
        });
        // This headless test has no texture backend. Consume the output explicitly; epaint
        // otherwise panics on drop after the overlay succeeds, hiding the regression result.
        output.textures_delta.clear();
    }

    #[test]
    fn modeling_review_old_undo_cannot_replace_another_document() {
        check_document_history_isolation(false);
    }

    #[test]
    fn modeling_review_old_redo_cannot_replace_another_document() {
        check_document_history_isolation(true);
    }

    fn check_document_history_isolation(redo: bool) {
        let mut world = box_world();
        select_all(&mut world).expect("select faces");
        set_tool(&mut world, ModelTool::Move);
        nudge(&mut world, Nudge::Right).expect("edit first document");
        if redo {
            assert!(crate::command::undo_world(&mut world));
        }
        world.resource_mut::<ModelingDocument>().mark_saved();
        let replacement =
            ModelingDocument::seed(PrimitiveShape::Box, [6.0, 4.0, 2.0]).expect("replacement box");
        let expected = replacement.to_file();
        open_document(&mut world, replacement);
        if redo {
            crate::command::redo_world(&mut world);
        } else {
            crate::command::undo_world(&mut world);
        }
        assert_eq!(
            doc(&world).mesh(),
            &expected.edit_mesh(),
            "an old document's {} must not overwrite the replacement",
            if redo { "redo" } else { "undo" }
        );
        assert!(!doc(&world).dirty(), "the replacement was never edited");
    }

    #[test]
    fn modeling_review_open_document_invalidates_preview_and_renderer_key() {
        let mut world = box_world();
        let (old_key, old_preview) = preview_mesh(&mut world).expect("first preview");
        let old_content_revision = regia_render::runtime::mesh_content_revision(old_key);
        let replacement =
            ModelingDocument::seed(PrimitiveShape::Box, [6.0, 4.0, 2.0]).expect("replacement box");
        let expected = build_preview(replacement.mesh(), &replacement.mesh().uvs, 1.0);
        open_document(&mut world, replacement);
        let (new_key, actual) = preview_mesh(&mut world).expect("replacement preview");
        assert_eq!(
            actual.0.iter().map(|v| v.position).collect::<Vec<_>>(),
            expected.0.iter().map(|v| v.position).collect::<Vec<_>>(),
            "opening a different revision-1 document must not reuse the old geometry"
        );
        assert!(!Arc::ptr_eq(&old_preview, &actual));
        assert!(
            old_key != new_key
                || regia_render::runtime::mesh_content_revision(new_key) > old_content_revision,
            "the renderer must observe replacement through a fresh key or a content revision"
        );
    }

    const SIZE: Vec2 = Vec2::new(800.0, 600.0);

    /// A position's bits with `-0.0` folded into `0.0` (the kernel's weld rule).
    fn weld_key(p: [f32; 3]) -> [u32; 3] {
        p.map(|c| (c + 0.0).to_bits())
    }

    /// A world with a 2 m box document open and the Modeling mode on.
    fn box_world() -> World {
        let mut world = World::new();
        let doc = ModelingDocument::seed(PrimitiveShape::Box, [2.0, 2.0, 2.0]).expect("box seed");
        open_document(&mut world, doc);
        set_active(&mut world, true);
        world
    }

    /// A camera above and in front of the box, looking at its center.
    fn camera() -> EditorCamera {
        EditorCamera {
            target: Vec3::ZERO,
            distance: 8.0,
            yaw: 0.4,
            pitch: 0.9,
            ..EditorCamera::default()
        }
    }

    /// The lowest-index triangle of the box's top (+Y) face and its centroid.
    fn top_triangle(mesh: &EditMesh) -> (u32, Vec3) {
        let (t, tri) = mesh
            .triangles
            .iter()
            .enumerate()
            .find(|(_, tri)| tri.iter().all(|&i| mesh.positions[i as usize][1] == 1.0))
            .expect("the box has a top face");
        let c = tri.iter().map(|&i| v3(mesh.positions[i as usize])).sum::<Vec3>() / 3.0;
        (t as u32, c)
    }

    fn pixel_of(camera: &EditorCamera, p: Vec3) -> Vec2 {
        project_to_screen(camera, p, SIZE).expect("in front of the camera")
    }

    /// A real click through the pointer path: move, press, release.
    fn click_at(world: &mut World, camera: &EditorCamera, pos: Vec2) {
        let base = PointerInput {
            pos: Some(pos),
            ..PointerInput::default()
        };
        handle_pointer(world, camera, SIZE, base);
        handle_pointer(
            world,
            camera,
            SIZE,
            PointerInput {
                pressed: true,
                down: true,
                ..base
            },
        );
        handle_pointer(
            world,
            camera,
            SIZE,
            PointerInput {
                released: true,
                ..base
            },
        );
    }

    fn bits(mesh: &EditMesh) -> Vec<[u32; 3]> {
        mesh.positions.iter().map(|p| p.map(f32::to_bits)).collect()
    }

    fn doc(world: &World) -> &ModelingDocument {
        world.resource::<ModelingDocument>()
    }

    /// Spec 127 § 13.4 (acceptance): a click in face mode selects the face under the
    /// pointer, and the selection survives tool changes made from the keyboard.
    #[test]
    fn modeling_mode_selects_a_face() {
        let mut world = box_world();
        let cam = camera();
        handle_key(&mut world, ModelKey::SelectMode(SelectMode::Face));
        let (top, centroid) = top_triangle(doc(&world).mesh());
        click_at(&mut world, &cam, pixel_of(&cam, centroid));
        let want: BTreeSet<u32> = [top].into();
        assert_eq!(
            doc(&world).selection.faces,
            want,
            "the click picked the top triangle"
        );
        assert_eq!(doc(&world).selection.mode, SelectMode::Face);
        for tool in [
            ModelKey::Tool(ModelTool::Move),
            ModelKey::Tool(ModelTool::Extrude),
            ModelKey::Tool(ModelTool::Bevel),
            ModelKey::Tool(ModelTool::LoopCut),
            ModelKey::Escape,
        ] {
            handle_key(&mut world, tool);
            assert_eq!(
                doc(&world).selection.faces,
                want,
                "the selection survives {tool:?}"
            );
        }
        assert_eq!(
            world.resource::<ModelingMode>().tool,
            ModelTool::Select,
            "Escape returns to Select"
        );
        // Shift adds, Ctrl removes, a plain click on empty space clears.
        let corner = pixel_of(&cam, Vec3::new(30.0, -30.0, 30.0));
        let mut input = PointerInput {
            pos: Some(corner),
            pressed: true,
            down: true,
            shift: true,
            ..PointerInput::default()
        };
        handle_pointer(&mut world, &cam, SIZE, input);
        input.pressed = false;
        input.down = false;
        input.released = true;
        handle_pointer(&mut world, &cam, SIZE, input);
        assert_eq!(
            doc(&world).selection.faces,
            want,
            "Shift on nothing keeps the selection"
        );
        click_at(&mut world, &cam, corner);
        assert!(
            doc(&world).selection.faces.is_empty(),
            "a plain click on nothing clears"
        );
    }

    /// Spec 127 § 5.6 and § 8 (acceptance): a pointer drag with the Move tool and a
    /// multi-frame Rotate drag both leave exactly `transform_selection(start, vertices,
    /// gizmo_matrix(..))`, bit for bit, with every untouched vertex bit-identical to the start;
    /// each drag is one undo entry that restores the start bit for bit.
    #[test]
    fn gizmo_transform_matches_kernel() {
        let mut world = box_world();
        let cam = camera();
        let (top, centroid) = top_triangle(doc(&world).mesh());
        click_at(&mut world, &cam, pixel_of(&cam, centroid));
        let start = doc(&world).mesh().clone();
        let vertices = doc(&world).selection.touched_vertices(&start);
        assert_eq!(vertices.len(), 3, "a face moves its three corners");
        let pivot = selection_pivot(&start, &vertices);
        let selected: BTreeSet<[u32; 3]> = vertices
            .iter()
            .map(|&v| weld_key(start.positions[v as usize]))
            .collect();
        let check = |world: &World, expected: &EditMesh| {
            let got = doc(world).mesh();
            assert_eq!(
                bits(got),
                bits(expected),
                "the gizmo result is the kernel's, bit for bit"
            );
            assert_eq!(got, expected);
            for (i, p) in start.positions.iter().enumerate() {
                if !selected.contains(&weld_key(*p)) {
                    assert_eq!(
                        got.positions[i].map(f32::to_bits),
                        p.map(f32::to_bits),
                        "untouched vertex {i} is bit-identical"
                    );
                }
            }
        };

        // Move: a real pointer drag over several frames.
        handle_key(&mut world, ModelKey::Tool(ModelTool::Move));
        let from = pixel_of(&cam, centroid);
        let steps = [Vec2::new(4.0, 1.0), Vec2::new(19.0, -7.0), Vec2::new(37.0, -12.5)];
        let mut input = PointerInput {
            pos: Some(from),
            pressed: true,
            down: true,
            ..PointerInput::default()
        };
        handle_pointer(&mut world, &cam, SIZE, input);
        input.pressed = false;
        for d in steps {
            input.pos = Some(from + d);
            handle_pointer(&mut world, &cam, SIZE, input);
        }
        input.down = false;
        input.released = true;
        handle_pointer(&mut world, &cam, SIZE, input);
        let last = steps[steps.len() - 1];
        let delta = drag_delta(ModelTool::Move, None, &cam, last).expect("move has a delta");
        let moved = edit::transform_selection(&start, &vertices, gizmo_matrix(pivot, delta)).expect("kernel");
        assert_ne!(bits(&moved), bits(&start), "the drag moved something");
        check(&world, &moved);
        assert_eq!(
            doc(&world).selection.faces,
            [top].into(),
            "the drag keeps the selection"
        );
        let mut undo = world.remove_resource::<UndoStack>().expect("an undo stack");
        assert_eq!(undo.undo_depth(), 1, "one drag is one undo entry");
        assert!(undo.undo(&mut world));
        assert_eq!(
            bits(doc(&world).mesh()),
            bits(&start),
            "undo restores the start bit for bit"
        );
        world.insert_resource(undo);

        // Rotate about Z: many update frames, one final angle.
        handle_key(&mut world, ModelKey::Tool(ModelTool::Rotate));
        handle_key(&mut world, ModelKey::Axis(GizmoAxis::Z));
        begin_drag(&mut world).expect("drag");
        for radians in [0.05, -0.2, 0.7, 0.3] {
            update_drag(
                &mut world,
                GizmoDelta::Rotate {
                    axis: GizmoAxis::Z,
                    radians,
                },
            )
            .expect("update");
        }
        end_drag(&mut world);
        let rotated = edit::transform_selection(
            &start,
            &vertices,
            gizmo_matrix(
                pivot,
                GizmoDelta::Rotate {
                    axis: GizmoAxis::Z,
                    radians: 0.3,
                },
            ),
        )
        .expect("kernel");
        check(&world, &rotated);

        // Escape mid-drag puts the start back and records nothing.
        let depth = world.resource::<UndoStack>().undo_depth();
        let before = doc(&world).mesh().clone();
        handle_key(&mut world, ModelKey::Tool(ModelTool::Scale));
        begin_drag(&mut world).expect("drag");
        update_drag(&mut world, GizmoDelta::Scale([2.0; 3])).expect("update");
        handle_key(&mut world, ModelKey::Escape);
        assert_eq!(bits(doc(&world).mesh()), bits(&before));
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    }

    /// Acceptance: the viewport's Extrude (keyboard: Ctrl+E, Enter) calls
    /// `extrude_faces`; its mesh hash equals a direct kernel call's, and undo/redo swap the
    /// two snapshots exactly.
    #[test]
    fn tool_extrude_uses_kernel() {
        let mut world = box_world();
        let cam = camera();
        let (top, centroid) = top_triangle(doc(&world).mesh());
        click_at(&mut world, &cam, pixel_of(&cam, centroid));
        let start = doc(&world).mesh().clone();
        world.resource_mut::<ModelingMode>().settings.extrude_distance = 0.5;
        handle_key(&mut world, ModelKey::Tool(ModelTool::Extrude));
        handle_key(&mut world, ModelKey::Apply);
        assert_eq!(world.resource::<ModelingMode>().last_error, None);
        let offset = extrude_offset(&start, &[top], 0.5).expect("offset");
        assert_eq!(offset, [0.0, 0.5, 0.0], "the top face extrudes straight up");
        let direct = edit::extrude_faces(&start, &[top], offset, None).expect("kernel");
        assert_eq!(
            doc(&world).mesh().hash(),
            direct.hash(),
            "the viewport extrude is the kernel's"
        );
        assert_ne!(direct.hash(), start.hash());
        assert_eq!(
            doc(&world).selection.faces,
            [top].into(),
            "the extruded face stays selected"
        );
        assert!(doc(&world).dirty());
        let mut undo = world.remove_resource::<UndoStack>().expect("an undo stack");
        assert_eq!(undo.undo_depth(), 1);
        assert!(undo.undo(&mut world));
        assert_eq!(doc(&world).mesh().hash(), start.hash());
        assert!(undo.redo(&mut world));
        assert_eq!(doc(&world).mesh().hash(), direct.hash());
        // A tool without a fitting selection is refused with a code, and changes nothing.
        handle_key(&mut world, ModelKey::Tool(ModelTool::Bevel));
        handle_key(&mut world, ModelKey::Apply);
        assert_eq!(
            world
                .resource::<ModelingMode>()
                .last_error
                .as_ref()
                .map(|e| e.code),
            Some(codes::BAD_SELECTION)
        );
        assert_eq!(doc(&world).mesh().hash(), direct.hash());
    }

    /// Keyboard operation (acceptance): every selection mode, element stepping,
    /// select all / clear, tool change and a tool's typed value are reachable without a pointer,
    /// and the default chords are distinct.
    #[test]
    fn keyboard_selects_and_changes_tools() {
        let mut world = box_world();
        let triangles = doc(&world).mesh().triangles.len() as u32;
        handle_key(&mut world, ModelKey::SelectMode(SelectMode::Face));
        handle_key(
            &mut world,
            ModelKey::Step {
                forward: true,
                extend: false,
            },
        );
        assert_eq!(doc(&world).selection.faces, [0].into());
        handle_key(
            &mut world,
            ModelKey::Step {
                forward: true,
                extend: true,
            },
        );
        assert_eq!(doc(&world).selection.faces, [0, 1].into());
        handle_key(
            &mut world,
            ModelKey::Step {
                forward: false,
                extend: false,
            },
        );
        assert_eq!(doc(&world).selection.faces, [triangles - 1].into(), "] / [ wrap");
        handle_key(&mut world, ModelKey::SelectAll);
        assert_eq!(doc(&world).selection.len(), triangles as usize);
        handle_key(&mut world, ModelKey::ClearSelection);
        assert!(doc(&world).selection.is_empty());

        handle_key(&mut world, ModelKey::SelectMode(SelectMode::Edge));
        handle_key(&mut world, ModelKey::SelectAll);
        let edges = doc(&world).selection.edges.len();
        assert_eq!(edges, 18, "a box has 12 edges plus 6 face diagonals");
        handle_key(&mut world, ModelKey::SelectMode(SelectMode::Vertex));
        handle_key(
            &mut world,
            ModelKey::Step {
                forward: true,
                extend: false,
            },
        );
        assert_eq!(doc(&world).selection.vertices, [0].into());
        assert_eq!(
            doc(&world).selection.edges.len(),
            edges,
            "other modes keep their sets"
        );

        // Tools and typed values from the keymap's chords.
        let resolve = |ctrl, key| {
            key_bindings()
                .into_iter()
                .find(|b| b.0 == ctrl && !b.1 && !b.2 && b.3 == key)
                .map(|b| b.4)
                .expect("bound")
        };
        handle_key(&mut world, resolve(true, egui::Key::E));
        assert_eq!(world.resource::<ModelingMode>().tool, ModelTool::Extrude);
        handle_key(&mut world, resolve(false, egui::Key::Plus));
        let d = world.resource::<ModelingMode>().settings.extrude_distance;
        assert_eq!(d, 0.25 + 0.05);
        handle_key(&mut world, resolve(true, egui::Key::B));
        assert_eq!(world.resource::<ModelingMode>().tool, ModelTool::Bevel);
        handle_key(&mut world, resolve(false, egui::Key::Period));
        assert_eq!(world.resource::<ModelingMode>().settings.bevel_segments, 2);
        handle_key(&mut world, resolve(true, egui::Key::R));
        assert_eq!(world.resource::<ModelingMode>().tool, ModelTool::LoopCut);
        handle_key(&mut world, resolve(false, egui::Key::W));
        assert_eq!(world.resource::<ModelingMode>().tool, ModelTool::Move);

        let chords: BTreeSet<_> = key_bindings()
            .iter()
            .map(|(c, s, a, k, _)| (*c, *s, *a, format!("{k:?}")))
            .collect();
        assert_eq!(chords.len(), key_bindings().len(), "no chord is bound twice");
    }

    /// A keyboard nudge with Move is one undo entry of exactly the kernel's transform.
    #[test]
    fn keyboard_nudge_is_one_kernel_transform() {
        let mut world = box_world();
        handle_key(&mut world, ModelKey::SelectMode(SelectMode::Vertex));
        handle_key(
            &mut world,
            ModelKey::Step {
                forward: true,
                extend: false,
            },
        );
        handle_key(&mut world, ModelKey::Tool(ModelTool::Move));
        let start = doc(&world).mesh().clone();
        handle_key(&mut world, ModelKey::Nudge(Nudge::Raise));
        let m = gizmo_matrix(
            selection_pivot(&start, &[0]),
            GizmoDelta::Translate([0.0, 0.1, 0.0]),
        );
        let want = edit::transform_selection(&start, &[0], m).expect("kernel");
        assert_eq!(bits(doc(&world).mesh()), bits(&want));
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    }

    /// Spec 127 § 13.7: with the mode off or no document open, the per-frame entry points do no
    /// work (counters stay at zero, no preview is built); with both, the preview rebuilds once
    /// per revision, not once per frame.
    #[test]
    fn idle_modeling_does_no_per_frame_work() {
        let cam = camera();
        let pointer = PointerInput {
            pos: Some(Vec2::new(10.0, 10.0)),
            ..PointerInput::default()
        };
        // Nothing at all.
        let mut world = World::new();
        for _ in 0..5 {
            frame_effects(&mut world);
            assert!(preview_mesh(&mut world).is_none());
            assert!(!handle_pointer(&mut world, &cam, SIZE, pointer));
        }
        assert!(
            !world.contains_resource::<ModelingMode>(),
            "an idle editor never creates the mode"
        );
        set_active(&mut world, false);
        assert!(!world.contains_resource::<ModelingMode>());
        // Mode on, no document.
        set_active(&mut world, true);
        for _ in 0..5 {
            frame_effects(&mut world);
            assert!(preview_mesh(&mut world).is_none());
            assert!(!handle_pointer(&mut world, &cam, SIZE, pointer));
        }
        let mode = world.resource::<ModelingMode>();
        assert_eq!((mode.frame_work, mode.preview_rebuilds, mode.picks), (0, 0, 0));
        // Document open, mode off.
        let mut world = box_world();
        set_active(&mut world, false);
        for _ in 0..5 {
            frame_effects(&mut world);
            assert!(preview_mesh(&mut world).is_none());
        }
        let mode = world.resource::<ModelingMode>();
        assert_eq!((mode.frame_work, mode.preview_rebuilds), (0, 0));
        // Live: one rebuild per revision.
        set_active(&mut world, true);
        for _ in 0..5 {
            frame_effects(&mut world);
        }
        assert_eq!(world.resource::<ModelingMode>().frame_work, 5);
        assert_eq!(world.resource::<ModelingMode>().preview_rebuilds, 1);
        let (key, mesh) = preview_mesh(&mut world).expect("a preview");
        assert_eq!(mesh.0.len(), doc(&world).mesh().triangles.len() * 3);
        handle_key(&mut world, ModelKey::SelectMode(SelectMode::Face));
        handle_key(&mut world, ModelKey::SelectAll);
        handle_key(&mut world, ModelKey::Delete);
        assert_eq!(
            world
                .resource::<ModelingMode>()
                .last_error
                .as_ref()
                .map(|e| e.code),
            Some(codes::INVALID_INPUT),
            "deleting everything is refused (empty document)"
        );
        handle_key(
            &mut world,
            ModelKey::Step {
                forward: true,
                extend: false,
            },
        );
        handle_key(&mut world, ModelKey::Delete);
        frame_effects(&mut world);
        let (key2, _) = preview_mesh(&mut world).expect("a preview");
        assert_ne!(key, key2, "a new revision gives a new mesh key");
        assert_eq!(world.resource::<ModelingMode>().preview_rebuilds, 2);
    }

    /// The pick radius scales with `appearance.ui_scale` (spec 127 § 8), and a vertex behind the
    /// box is not picked through it (depth test).
    #[test]
    fn pick_radius_scales_and_vertices_are_depth_tested() {
        assert_eq!(pick_radius(1.0), PICK_RADIUS_PX);
        assert_eq!(pick_radius(2.0), 2.0 * PICK_RADIUS_PX);
        assert_eq!(pick_radius(f32::NAN), PICK_RADIUS_PX);
        let mut world = box_world();
        let cam = camera();
        let mut doc = world.resource_mut::<ModelingDocument>();
        let conn = doc.connectivity().expect("connectivity");
        let mesh = doc.mesh().clone();
        // The corner farthest from the eye is hidden; the nearest is visible.
        let eye = cam.eye();
        let by_distance = |far: bool| {
            (0..mesh.positions.len() as u32)
                .max_by(|&a, &b| {
                    let da = (v3(mesh.positions[a as usize]) - eye).length();
                    let db = (v3(mesh.positions[b as usize]) - eye).length();
                    let o = da.total_cmp(&db);
                    if far { o } else { o.reverse() }
                })
                .expect("vertices")
        };
        let (far, near) = (by_distance(true), by_distance(false));
        let at = |v: u32| pixel_of(&cam, v3(mesh.positions[v as usize]));
        let picked = pick(
            &mesh,
            &conn,
            SelectMode::Vertex,
            &cam,
            at(near),
            SIZE,
            PICK_RADIUS_PX,
        );
        let near_key = weld_key(mesh.positions[near as usize]);
        assert!(
            matches!(picked, Some(ModelPick::Vertex(v)) if weld_key(mesh.positions[v as usize]) == near_key)
        );
        let far_key = weld_key(mesh.positions[far as usize]);
        let picked = pick(&mesh, &conn, SelectMode::Vertex, &cam, at(far), SIZE, 2.0);
        assert!(
            !matches!(picked, Some(ModelPick::Vertex(v)) if weld_key(mesh.positions[v as usize]) == far_key),
            "the hidden corner is not picked through the box"
        );
    }

    /// A gizmo matrix keeps the pivot fixed for rotation and scale.
    #[test]
    fn gizmo_matrix_fixes_the_pivot() {
        let pivot = [0.5, 1.0, -2.0];
        for delta in [
            GizmoDelta::Rotate {
                axis: GizmoAxis::X,
                radians: 0.7,
            },
            GizmoDelta::Rotate {
                axis: GizmoAxis::Y,
                radians: -1.1,
            },
            GizmoDelta::Rotate {
                axis: GizmoAxis::Z,
                radians: 2.0,
            },
            GizmoDelta::Scale([2.0, 0.5, 3.0]),
        ] {
            let m = gizmo_matrix(pivot, delta);
            let p = [
                m[0] * pivot[0] + m[1] * pivot[1] + m[2] * pivot[2] + m[3],
                m[4] * pivot[0] + m[5] * pivot[1] + m[6] * pivot[2] + m[7],
                m[8] * pivot[0] + m[9] * pivot[1] + m[10] * pivot[2] + m[11],
            ];
            for (got, want) in p.iter().zip(pivot) {
                assert!((got - want).abs() < 1e-5, "{delta:?}: {p:?}");
            }
        }
    }

    /// A `.model.ron` document opens through the format type of `regia_asset_pipeline`
    /// (8181's), and a bad file gives a code.
    #[test]
    fn documents_load_through_the_saved_format() {
        let seeded = ModelingDocument::seed(PrimitiveShape::Cylinder, [1.0, 1.0, 2.0]).expect("seed");
        let text = seeded.to_file().to_ron().expect("ron");
        let dir = regia_test_utils::unique_temp_dir("regia_modeling_open");
        let path = dir.join("column.model.ron");
        let tmp = dir.join("column.model.ron.tmp");
        std::fs::write(&tmp, &text).expect("write");
        std::fs::rename(&tmp, &path).expect("rename");
        let opened = ModelingDocument::open(&path).expect("open");
        assert_eq!(opened.mesh(), seeded.mesh());
        assert!(!opened.dirty());
        let missing = ModelingDocument::open(&dir.join("nope.model.ron")).expect_err("missing");
        assert_eq!(missing.code, codes::READ_FAILED);
        let bad = ModelingDocument::from_ron("(format_version: 99)").expect_err("future");
        assert!(bad.code.starts_with("model_"), "{bad:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
