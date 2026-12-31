// SPDX-License-Identifier: MPL-2.0
//! Interactive UV editor data model, deterministic UV operations, 2D view state, checker preview
//! material, per-entity level previews and agent surface for polygon-modeling documents
//! (ADR-14250, ADR-14893).
//!
//! - **Multi-channel UVs in `.model.ron` v2 and glTF.** Channel 0 lives in `EditMesh::uvs` (the
//!   render channel, persisting in `.model.ron` v2 and glTF `TEXCOORD_0`). Extra channels
//!   (`1..MAX_UV_CHANNELS`) and canonical seam edges live in [`ModelUvData`] on
//!   [`crate::modeling::ModelingDocument`] and persist in both `.model.ron` v2 (`extra_uvs`,
//!   `uv_seams`) and glTF `TEXCOORD_1..TEXCOORD_7`.
//! - **Single global undo stack.** Every channel edit, seam cut/sew, split, unwrap, project, pack,
//!   align, distribute, transform and direct UV write records one [`crate::modeling::ModelEdit`]
//!   command on [`crate::command::UndoStack`] (with drag coalescing for continuous transforms).
//!   View state ([`UvEditorState`]) and editor-only level preview overrides ([`LevelUvPreviews`])
//!   stay off the undo stack.
//! - **One code path.** The free functions in this module are called identically by the agent
//!   surface ([`agent`]) and editor UI controls.

pub mod agent;
pub mod ops;
pub mod panel;
pub mod preview;
pub mod projection_gizmo;
#[cfg(test)]
mod tests;
pub mod tools;

pub use preview::{
    ASYNC_UNWRAP_TRIANGLE_THRESHOLD, EntityUvPreviewMode, EntityUvPreviewOverride, LevelUvPreviews,
    UvAsyncJob, apply_level_uv_previews, build_numbered_checker_texture, clear_all_level_previews,
    default_preview_density, numbered_checker_material, poll_async_unwrap, sample_entity_uv_preview,
    set_entity_multi_tile_preview, set_entity_uv_preview, start_async_auto_unwrap,
};
pub use projection_gizmo::{
    MIN_PROJECTION_SCALE, PROJECTION_GIZMO_PICK_RADIUS_PX, ProjectionFrame, ProjectionGizmoDrawReport,
    ProjectionGizmoHandle, UvProjectionGizmo, cancel_projection_gizmo_drag, close_projection_gizmo,
    drag_projection_gizmo_handle, handle_projection_gizmo_pointer, is_projection_gizmo_live,
    open_projection_gizmo, paint_projection_gizmo_overlay, pick_projection_gizmo_handle, project_with_frame,
    run_project_with_frame, viewport_projection_gizmo_input,
};
pub use tools::{
    PackExtendedOptions, PackExtendedReport, PackMode, SewReport, UnwrapIslandsReport, UvAlignAnchor,
    UvChannelStats, UvOverlapStats, UvPivotMode, UvProjectMode, UvStretchStats,
};

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use regia_asset_pipeline::modeling_document::{MAX_UV_CHANNELS, MODELING_DOCUMENT_SUFFIX};
use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use regia_gen::edit::{self, EditMesh};
use regia_render::{LabMaterial, LabTexture};

use crate::modeling::{ModelingDocument, ModelingError};

/// Minimum zoom factor of the 2D UV canvas.
pub const MIN_UV_ZOOM: f32 = 0.1;

/// Maximum zoom factor of the 2D UV canvas.
pub const MAX_UV_ZOOM: f32 = 64.0;

/// Minimum checker tiling frequency in the 3D level preview.
pub const MIN_CHECKER_TILES: f32 = 1.0;

/// Maximum checker tiling frequency in the 3D level preview.
pub const MAX_CHECKER_TILES: f32 = 128.0;

/// Minimum grid subdivisions per UV unit in the 2D view.
pub const MIN_GRID_SUBDIVISIONS: u32 = 1;

/// Maximum grid subdivisions per UV unit in the 2D view.
pub const MAX_GRID_SUBDIVISIONS: u32 = 64;

/// Maximum packing / unwrap margin in UV units (each side of an island).
pub const MAX_UV_MARGIN: f32 = 0.25;

/// Default auto-unwrap angle threshold in degrees.
pub const DEFAULT_UNWRAP_ANGLE_DEG: f32 = 66.0;

/// Default island packing margin in UV units.
pub const DEFAULT_UV_MARGIN: f32 = 0.01;

/// Default checker tile density (cells per UV unit).
pub const DEFAULT_CHECKER_TILES: f32 = 8.0;

/// Material key used by the 3D viewport renderer when UV checker preview is enabled on the
/// modeling preview mesh.
pub const MODEL_CHECKER_MATERIAL_KEY: u64 = 0xed17_1005;

// ---------------------------------------------------------------------------------------------
// Error codes

/// Lowercase ASCII error codes for UV editor operations (`book/agents/uv-editor.md`).
pub mod codes {
    /// No polygon-modeling document is open.
    pub const NO_DOCUMENT: &str = "uv_no_document";
    /// Requested UV channel index is out of range for the open document.
    pub const INVALID_CHANNEL: &str = "uv_invalid_channel";
    /// Selection is empty or invalid for the requested operation (e.g. distribute needs >= 3 islands).
    pub const BAD_SELECTION: &str = "uv_bad_selection";
    /// A parameter or mesh input is invalid (non-finite value, bad range, unknown op/mode, bad path).
    pub const INVALID_INPUT: &str = "uv_invalid_input";
    /// Operation would exceed a document cap (vertex limit, triangle limit or `MAX_UV_CHANNELS`).
    pub const LIMIT_REACHED: &str = "uv_limit_reached";
    /// Saving or loading a model document or texture failed.
    pub const IO_ERROR: &str = "uv_io_error";
    /// Document is opened read-only (imported mesh); convert to a model document before editing.
    pub const READ_ONLY: &str = "uv_read_only";
}

/// Failure returned by a UV editor operation. `code` is one of [`codes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UvError {
    /// Lowercase ASCII error code (`a-z0-9_`).
    pub code: &'static str,
    /// Human-readable reason.
    pub message: String,
}

impl UvError {
    /// Builds a new error with `code` and `message`.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub(crate) fn no_document() -> Self {
        Self::new(codes::NO_DOCUMENT, "no modeling document is open")
    }

    pub(crate) fn invalid_channel(channel: usize, count: usize) -> Self {
        Self::new(
            codes::INVALID_CHANNEL,
            format!("UV channel {channel} is out of range (document has {count} channel(s))"),
        )
    }

    pub(crate) fn bad_selection(message: impl Into<String>) -> Self {
        Self::new(codes::BAD_SELECTION, message)
    }

    pub(crate) fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(codes::INVALID_INPUT, message)
    }

    pub(crate) fn limit_reached(message: impl Into<String>) -> Self {
        Self::new(codes::LIMIT_REACHED, message)
    }

    pub(crate) fn read_only() -> Self {
        Self::new(
            codes::READ_ONLY,
            "mesh is open read-only; convert to a model document before editing UVs",
        )
    }
}

impl std::fmt::Display for UvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for UvError {}

impl From<ModelingError> for UvError {
    fn from(err: ModelingError) -> Self {
        let code = match err.code {
            crate::modeling::codes::NO_DOCUMENT => codes::NO_DOCUMENT,
            crate::modeling::codes::BAD_SELECTION => codes::BAD_SELECTION,
            crate::modeling::codes::LIMIT_REACHED => codes::LIMIT_REACHED,
            _ => codes::INVALID_INPUT,
        };
        Self::new(code, err.message)
    }
}

// ---------------------------------------------------------------------------------------------
// Document UV payload (snapshotted on the global undo stack with `EditMesh`)

/// Per-document UV side data stored alongside [`EditMesh`] on [`ModelingDocument`]: extra UV
/// channels (`TEXCOORD_1..TEXCOORD_7`) and canonical seam edges.
///
/// Channel 0 always lives in `EditMesh::uvs` so `.model.ron` v1 and every modeling kernel op
/// stay in sync without format changes. Every extra channel has `len() == mesh.positions.len()`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelUvData {
    /// Additional UV channels starting at index 1 (`extra_channels[0]` is UV channel 1).
    pub extra_channels: Vec<Vec<[f32; 2]>>,
    /// Marked seam edges as canonical vertex index pairs `(a, b)` with `a < b`.
    pub seams: BTreeSet<(u32, u32)>,
}

impl ModelUvData {
    /// Total UV channels on `mesh` (0 when `mesh.uvs` is empty and no extra channels exist).
    #[must_use]
    pub fn channel_count(&self, mesh: &EditMesh) -> usize {
        if mesh.uvs.is_empty() {
            0
        } else {
            1 + self.extra_channels.len()
        }
    }

    /// Returns channel `index` as a slice of per-vertex `[u, v]` coordinates.
    #[must_use]
    pub fn channel<'a>(&'a self, mesh: &'a EditMesh, index: usize) -> Option<&'a [[f32; 2]]> {
        if index == 0 {
            (!mesh.uvs.is_empty()).then_some(mesh.uvs.as_slice())
        } else {
            self.extra_channels.get(index - 1).map(Vec::as_slice)
        }
    }

    /// Validates that every extra channel matches `mesh.positions.len()`, stays finite, does not
    /// exist without UV0, and stays within `MAX_UV_CHANNELS`.
    ///
    /// # Errors
    ///
    /// [`codes::LIMIT_REACHED`] above `MAX_UV_CHANNELS`, [`codes::INVALID_INPUT`] for mismatched
    /// lengths or non-finite values.
    pub fn validate(&self, mesh: &EditMesh) -> Result<(), UvError> {
        if !self.extra_channels.is_empty() && mesh.uvs.is_empty() {
            return Err(UvError::invalid_input(
                "extra UV channels require UV channel 0 on the mesh",
            ));
        }
        let total = self.channel_count(mesh);
        if total > MAX_UV_CHANNELS {
            return Err(UvError::limit_reached(format!(
                "{total} UV channels exceeds the limit of {MAX_UV_CHANNELS}"
            )));
        }
        for (i, ch) in self.extra_channels.iter().enumerate() {
            if ch.len() != mesh.positions.len() {
                return Err(UvError::invalid_input(format!(
                    "UV channel {} has {} entries for {} positions",
                    i + 1,
                    ch.len(),
                    mesh.positions.len()
                )));
            }
            if ch.iter().flatten().any(|v| !v.is_finite()) {
                return Err(UvError::invalid_input(format!(
                    "UV channel {} contains a non-finite coordinate",
                    i + 1
                )));
            }
        }
        Ok(())
    }

    /// Reconciles extra channels and seams after a topology edit changed `mesh`: resizes extra
    /// channels to `mesh.positions.len()` (clearing them if UV0 was cleared) and drops seam pairs
    /// whose indices are no longer in range.
    pub fn reconcile_with_mesh(&mut self, mesh: &EditMesh) {
        let n = mesh.positions.len();
        if mesh.uvs.is_empty() {
            self.extra_channels.clear();
        } else {
            for ch in &mut self.extra_channels {
                if ch.len() != n {
                    ch.resize(n, [0.0, 0.0]);
                }
            }
        }
        let max_v = n as u32;
        self.seams.retain(|&(a, b)| a < max_v && b < max_v && a != b);
    }
}

// ---------------------------------------------------------------------------------------------
// View state and selection (off the undo stack)

/// Element selection mode inside the 2D UV editor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum UvSelectMode {
    /// Individual UV vertices.
    Vertex,
    /// UV edges as `(a, b)` with `a < b`.
    Edge,
    /// Individual UV triangles (shared with 3D modeling faces).
    Triangle,
    /// Whole connected UV islands.
    #[default]
    Island,
    /// Whole mesh (all islands/vertices).
    Mesh,
}

impl UvSelectMode {
    /// All modes in UI order.
    pub const ALL: [Self; 5] = [Self::Vertex, Self::Edge, Self::Triangle, Self::Island, Self::Mesh];

    /// Stable lowercase id (`vertex`, `edge`, `triangle`, `island`, `mesh`).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::Edge => "edge",
            Self::Triangle => "triangle",
            Self::Island => "island",
            Self::Mesh => "mesh",
        }
    }

    /// Parses a mode id.
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.id() == id)
    }
}

/// Active selection in the 2D UV editor. Session state, never saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UvSelection {
    /// What clicks and box select target.
    pub mode: UvSelectMode,
    /// Selected vertex indices in the active UV channel.
    pub vertices: BTreeSet<u32>,
    /// Selected edges as `(a, b)` with `a < b`.
    pub edges: BTreeSet<(u32, u32)>,
    /// Selected triangle indices (synchronized with 3D modeling faces).
    pub triangles: BTreeSet<u32>,
    /// Selected island ids (from [`ops::find_islands`]).
    pub islands: BTreeSet<usize>,
}

impl UvSelection {
    /// Clears all selected sets while keeping `mode`.
    pub fn clear(&mut self) {
        self.vertices.clear();
        self.edges.clear();
        self.triangles.clear();
        self.islands.clear();
    }

    /// Drops indices that exceed the mesh's vertex or island count.
    pub fn retain_valid(&mut self, vertex_count: usize, island_count: usize) {
        let v = vertex_count as u32;
        self.vertices.retain(|&i| i < v);
        self.edges.retain(|&(a, b)| a < v && b < v);
        self.islands.retain(|&id| id < island_count);
    }

    /// Drops triangle indices past `triangle_count`.
    pub fn retain_triangles(&mut self, triangle_count: usize) {
        let t = triangle_count as u32;
        self.triangles.retain(|&i| i < t);
    }
}

/// Pan, zoom and display settings of the 2D UV viewport. Pure view state (off the undo stack).
#[derive(Debug, Clone, PartialEq)]
pub struct UvView2D {
    /// UV coordinate at the center of the 2D canvas.
    pub center: [f32; 2],
    /// Zoom multiplier (1.0 fits the `[0, 1]^2` UV tile comfortably inside the canvas).
    pub zoom: f32,
    /// Grid subdivisions per `[0, 1]` UV unit (`1..=64`).
    pub grid_subdivisions: u32,
    /// Draw grid lines over the UV canvas.
    pub show_grid: bool,
    /// Draw numbered UV coordinate rulers along the top and left canvas edges.
    pub show_rulers: bool,
    /// Whether interactive UV transforms snap to grid intersections.
    pub snap_to_grid: bool,
    /// Draw marked seams highlighted in the 2D and 3D views.
    pub show_seams: bool,
    /// Draw a subtle checker backdrop behind the `[0, 1]^2` UV tile in the 2D view.
    pub show_checker_backdrop: bool,
    /// Tint triangles in the 2D view by area stretch (blue = squashed, red = stretched).
    pub show_stretch: bool,
    /// Highlight overlapping UV triangles in the 2D view.
    pub show_overlap: bool,
    /// Tile the background backdrop across tiles beyond tile 1001 (`[0, 1]^2`).
    pub tile_background: bool,
    /// Optional project-relative texture path displayed behind tile 1001.
    pub background_texture: Option<String>,
}

impl Default for UvView2D {
    fn default() -> Self {
        Self {
            center: [0.5, 0.5],
            zoom: 1.0,
            grid_subdivisions: 8,
            show_grid: true,
            show_rulers: true,
            snap_to_grid: false,
            show_seams: true,
            show_checker_backdrop: true,
            show_stretch: false,
            show_overlap: false,
            tile_background: false,
            background_texture: None,
        }
    }
}

impl UvView2D {
    /// Pixels per UV unit for a canvas of logical size `rect_size` (using an 85% margin at zoom 1).
    #[must_use]
    pub fn pixels_per_unit(&self, rect_size: Vec2) -> f32 {
        let side = rect_size.x.min(rect_size.y).max(1.0);
        side * 0.85 * self.zoom.clamp(MIN_UV_ZOOM, MAX_UV_ZOOM)
    }

    /// Maps a UV coordinate `(u, v)` (V upward) into canvas-local screen coordinates (Y downward).
    #[must_use]
    pub fn uv_to_screen(&self, uv: [f32; 2], rect_min: Vec2, rect_size: Vec2) -> Vec2 {
        let scale = self.pixels_per_unit(rect_size);
        let mid = rect_min + rect_size * 0.5;
        Vec2::new(
            mid.x + (uv[0] - self.center[0]) * scale,
            mid.y - (uv[1] - self.center[1]) * scale,
        )
    }

    /// Maps a canvas screen position (Y downward) back into UV space (V upward).
    #[must_use]
    pub fn screen_to_uv(&self, screen: Vec2, rect_min: Vec2, rect_size: Vec2) -> [f32; 2] {
        let scale = self.pixels_per_unit(rect_size);
        let mid = rect_min + rect_size * 0.5;
        [
            self.center[0] + (screen.x - mid.x) / scale,
            self.center[1] - (screen.y - mid.y) / scale,
        ]
    }

    /// Snaps `uv` to the nearest grid intersection when `snap_to_grid` is enabled.
    #[must_use]
    pub fn snap(&self, uv: [f32; 2]) -> [f32; 2] {
        if !self.snap_to_grid {
            return uv;
        }
        let step = 1.0
            / self
                .grid_subdivisions
                .clamp(MIN_GRID_SUBDIVISIONS, MAX_GRID_SUBDIVISIONS) as f32;
        [(uv[0] / step).round() * step, (uv[1] / step).round() * step]
    }

    /// Pans the view by a screen-space pointer delta.
    pub fn pan_by_screen_delta(&mut self, delta: Vec2, rect_size: Vec2) {
        let scale = self.pixels_per_unit(rect_size);
        self.center[0] -= delta.x / scale;
        self.center[1] += delta.y / scale;
    }

    /// Zooms by `factor` while keeping `anchor_uv` stationary under the cursor.
    pub fn zoom_at(&mut self, factor: f32, anchor_uv: [f32; 2]) {
        if !(factor.is_finite() && factor > 0.0) {
            return;
        }
        let old = self.zoom.clamp(MIN_UV_ZOOM, MAX_UV_ZOOM);
        let new = (old * factor).clamp(MIN_UV_ZOOM, MAX_UV_ZOOM);
        let ratio = old / new;
        self.center[0] = anchor_uv[0] + (self.center[0] - anchor_uv[0]) * ratio;
        self.center[1] = anchor_uv[1] + (self.center[1] - anchor_uv[1]) * ratio;
        self.zoom = new;
    }

    /// Frames the axis-aligned UV rectangle `[min, max]` inside the canvas.
    pub fn frame_bounds(&mut self, min: [f32; 2], max: [f32; 2]) {
        let span_u = (max[0] - min[0]).abs();
        let span_v = (max[1] - min[1]).abs();
        let span = span_u.max(span_v).max(1e-3);
        self.center = [0.5 * (min[0] + max[0]), 0.5 * (min[1] + max[1])];
        self.zoom = (1.0 / span).clamp(MIN_UV_ZOOM, MAX_UV_ZOOM);
    }
}

/// World resource holding the UV editor's session/view state (never on the undo stack).
#[derive(Resource, Debug, Clone)]
pub struct UvEditorState {
    /// Whether the 2D UV editor panel is open beside the 3D viewport.
    pub open: bool,
    /// Active UV channel being inspected and edited (0-based).
    pub active_channel: usize,
    /// Whether live UV checker preview is enabled on the 3D preview mesh in the level.
    pub checker_preview: bool,
    /// Checker cells per UV unit on the 3D preview mesh (`1..=128`).
    pub checker_tiles: f32,
    /// 2D UV canvas camera and grid settings.
    pub view: UvView2D,
    /// Active UV element selection.
    pub selection: UvSelection,
    /// True when viewing an imported (non-model) mesh before converting to a `.model.ron` document.
    pub read_only: bool,
    /// Source asset path for a read-only mesh awaiting conversion.
    pub read_only_source_asset: Option<String>,
    /// True while the 2D UV canvas holds keyboard focus (suppresses 3D level-viewport hotkeys).
    pub canvas_focused: bool,
    /// Interactive 3D UV projection gizmo state (ADR-16593).
    pub projection_gizmo: UvProjectionGizmo,
    /// Most recent non-fatal warning (e.g. border edge on sew or tangent flip on mirror).
    pub last_warning: Option<String>,
    /// Most recent refusal, for panel status display.
    pub last_error: Option<UvError>,
}

impl Default for UvEditorState {
    fn default() -> Self {
        Self {
            open: false,
            active_channel: 0,
            checker_preview: false,
            checker_tiles: DEFAULT_CHECKER_TILES,
            view: UvView2D::default(),
            selection: UvSelection::default(),
            read_only: false,
            read_only_source_asset: None,
            canvas_focused: false,
            projection_gizmo: UvProjectionGizmo::default(),
            last_warning: None,
            last_error: None,
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Operation parameters and reports

/// One connected UV island in a channel.
#[derive(Debug, Clone, PartialEq)]
pub struct UvIsland {
    /// Deterministic island index (`0..islands.len()`), sorted by lowest triangle index.
    pub id: usize,
    /// Triangle indices belonging to this island, sorted ascending.
    pub triangles: Vec<u32>,
    /// Unique vertex indices used by this island, sorted ascending.
    pub vertices: Vec<u32>,
    /// Minimum `[u, v]` corner of the island's axis-aligned bounding box.
    pub bounds_min: [f32; 2],
    /// Maximum `[u, v]` corner of the island's axis-aligned bounding box.
    pub bounds_max: [f32; 2],
    /// Unsigned UV surface area.
    pub area_uv: f32,
    /// 3D surface area in square meters.
    pub area_3d: f32,
    /// Whether the island's net signed UV area is negative (mirrored/inverted winding).
    pub flipped: bool,
}

/// Summary metrics for one UV channel of the open model document.
#[derive(Debug, Clone, PartialEq)]
pub struct UvChannelSummary {
    /// Channel index (`0` = UV0, `1` = UV1, …).
    pub index: usize,
    /// Number of UV vertices in this channel.
    pub vertices: usize,
    /// Number of connected UV islands.
    pub islands: usize,
    /// Minimum `[u, v]` across all vertices in this channel.
    pub bounds_min: [f32; 2],
    /// Maximum `[u, v]` across all vertices in this channel.
    pub bounds_max: [f32; 2],
    /// Total unsigned UV area clamped to `[0, 1]` coverage reference.
    pub coverage: f32,
    /// Number of triangles with negative signed UV area.
    pub flipped_triangles: usize,
    /// Mean texel density (`sqrt(area_uv / area_3d)` scaled to a 1024 px reference texture).
    pub mean_texel_density: f32,
}

/// How a newly added UV channel is initialized.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UvChannelInit {
    /// All vertices start at `[0.0, 0.0]`.
    #[default]
    Zero,
    /// Tri-planar box projection.
    Box,
    /// Automatic angle-based unwrap and pack into `[0, 1]^2`.
    Unwrap,
}

impl UvChannelInit {
    /// Parses an initialization id (`zero`, `box`, `unwrap`).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "zero" => Some(Self::Zero),
            "box" => Some(Self::Box),
            "unwrap" => Some(Self::Unwrap),
            _ => None,
        }
    }
}

/// Algorithm used by [`auto_unwrap`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UnwrapMethod {
    /// Normal-cone chart segmentation respecting marked seams, projected to each chart's plane,
    /// rotated to its minimum-area box, and packed into `[0, 1]^2`.
    #[default]
    AngleBased,
    /// Seam-bounded Least Squares Conformal Map (LSCM) per open chart (falling back to angle
    /// segmentation on closed components without seams), normalized by 3D area and packed.
    Conformal,
    /// Fast automatic unwrap delegating to the existing atlas generator
    /// (`regia_asset_pipeline::atlas::generate`).
    Fast,
    /// The atlas generator with its `foil` backend: charts cut along creases and hidden edges.
    Foil,
}

impl UnwrapMethod {
    /// Parses an unwrap method id (`angle`, `conformal`, `fast`, `foil`).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "angle" => Some(Self::AngleBased),
            "conformal" => Some(Self::Conformal),
            "fast" => Some(Self::Fast),
            "foil" => Some(Self::Foil),
            _ => None,
        }
    }

    /// Stable lowercase id (`angle`, `conformal`, `fast`, `foil`).
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::AngleBased => "angle",
            Self::Conformal => "conformal",
            Self::Fast => "fast",
            Self::Foil => "foil",
        }
    }
}

/// Alignment mode for UV islands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UvAlign {
    /// Align minimum U edges.
    Left,
    /// Align maximum U edges.
    Right,
    /// Align horizontal centers.
    CenterH,
    /// Align minimum V edges.
    Bottom,
    /// Align maximum V edges.
    Top,
    /// Align vertical centers.
    CenterV,
}

impl UvAlign {
    /// Parses an alignment mode id (`left`, `right`, `center_h`, `bottom`, `top`, `center_v`).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "center_h" => Some(Self::CenterH),
            "bottom" => Some(Self::Bottom),
            "top" => Some(Self::Top),
            "center_v" => Some(Self::CenterV),
            _ => None,
        }
    }
}

/// Distribution mode for UV islands (requires at least 3 islands).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UvDistribute {
    /// Equal gaps between island bounding boxes along U.
    Horizontal,
    /// Equal gaps between island bounding boxes along V.
    Vertical,
    /// Equal spacing between island centers along U.
    HorizontalCenters,
    /// Equal spacing between island centers along V.
    VerticalCenters,
}

impl UvDistribute {
    /// Parses a distribute mode id (`horizontal`, `vertical`, `horizontal_centers`, `vertical_centers`).
    #[must_use]
    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "horizontal" => Some(Self::Horizontal),
            "vertical" => Some(Self::Vertical),
            "horizontal_centers" => Some(Self::HorizontalCenters),
            "vertical_centers" => Some(Self::VerticalCenters),
            _ => None,
        }
    }
}

/// 2D affine transform applied to selected UV vertices or islands.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UvTransformParams {
    /// Translation `[du, dv]`.
    pub translate: [f32; 2],
    /// Counter-clockwise rotation in degrees around `pivot`.
    pub rotate_deg: f32,
    /// Non-uniform scale `[su, sv]` around `pivot`.
    pub scale: [f32; 2],
    /// Pivot in UV space; `None` uses the selection bounding-box center.
    pub pivot: Option<[f32; 2]>,
}

impl Default for UvTransformParams {
    fn default() -> Self {
        Self {
            translate: [0.0, 0.0],
            rotate_deg: 0.0,
            scale: [1.0, 1.0],
            pivot: None,
        }
    }
}

/// Result report of [`auto_unwrap`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UnwrapReport {
    /// Number of UV islands produced.
    pub islands: usize,
    /// Number of vertices duplicated to open chart seams.
    pub split_vertices: usize,
    /// Fraction of the `[0, 1]^2` UV square covered by packed island bounding boxes.
    pub fill_ratio: f32,
}

/// Result report of [`pack`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PackReport {
    /// Number of islands packed.
    pub islands: usize,
    /// Uniform scale factor applied to fit the target bounds.
    pub scale: f32,
    /// Fraction of the target bounds covered by packed island bounding boxes.
    pub fill_ratio: f32,
}

/// Result report of [`save_model_ron`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveModelRonReport {
    /// Project-relative `.model.ron` path written.
    pub path: String,
    /// Format version written (`modeling-document` v1).
    pub format_version: u32,
    /// Number of UV channels persisted in `.model.ron` (`0` or `1`).
    pub saved_channels: usize,
    /// Number of extra UV channels (`TEXCOORD_1..`) not represented in `.model.ron` v1 (export to
    /// `.glb` via `editor.model_export` to persist all channels).
    pub extra_channels_omitted: usize,
}

// ---------------------------------------------------------------------------------------------
// Checker preview material for the 3D level viewport

/// Builds the deterministic 4×4-cell UV checker texture (128×128 RGBA) with numbered cells
/// (`0..F`), U (red) and V (green) directional tinting and cell boundary lines so stretch, shear
/// and inversion are immediately legible in the 3D level viewport.
#[must_use]
pub fn build_checker_texture() -> LabTexture {
    preview::build_numbered_checker_texture()
}

/// Shared unlit checker material drawn on the modeling preview mesh while
/// [`UvEditorState::checker_preview`] is enabled.
#[must_use]
pub fn checker_preview_material() -> &'static Arc<LabMaterial> {
    static MATERIAL: OnceLock<Arc<LabMaterial>> = OnceLock::new();
    MATERIAL.get_or_init(|| {
        Arc::new(LabMaterial {
            base_color: [1.0; 4],
            unlit: true,
            albedo: Some(build_checker_texture()),
            ..LabMaterial::default()
        })
    })
}

/// Whether the 3D viewport should render the modeling preview mesh with the UV checker material.
#[must_use]
pub fn is_checker_preview_active(world: &World) -> bool {
    world
        .get_resource::<UvEditorState>()
        .is_some_and(|s| s.checker_preview)
}

/// Whether the 2D UV canvas currently holds keyboard focus (suppressing 3D viewport hotkeys).
#[must_use]
pub fn is_canvas_focused(world: &World) -> bool {
    world
        .get_resource::<UvEditorState>()
        .is_some_and(|s| s.open && s.canvas_focused)
}

/// Active UV channel and optional checker UV scale `(channel, uv_scale)` read by
/// [`crate::modeling::preview_mesh`].
#[must_use]
pub(crate) fn preview_uv_settings(world: &World) -> (usize, f32) {
    let Some(state) = world.get_resource::<UvEditorState>() else {
        return (0, 1.0);
    };
    let uv_scale = if state.checker_preview {
        // The procedural checker texture holds 4 cells per UV repeat.
        state.checker_tiles.clamp(MIN_CHECKER_TILES, MAX_CHECKER_TILES) / 4.0
    } else {
        1.0
    };
    (state.active_channel, uv_scale)
}

// ---------------------------------------------------------------------------------------------
// World-level actions (shared by UI and agent methods)

fn resolve_channel(world: &World, explicit: Option<usize>) -> Result<usize, UvError> {
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(UvError::no_document)?;
    let count = doc.uv_channel_count();
    let ch = explicit.unwrap_or_else(|| {
        world
            .get_resource::<UvEditorState>()
            .map_or(0, |s| s.active_channel)
    });
    if ch >= count {
        return Err(UvError::invalid_channel(ch, count));
    }
    Ok(ch)
}

fn clamp_active_channel(world: &mut World) {
    let count = world
        .get_resource::<ModelingDocument>()
        .map_or(0, ModelingDocument::uv_channel_count);
    if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
        if count == 0 {
            state.active_channel = 0;
        } else if state.active_channel >= count {
            state.active_channel = count - 1;
        }
    }
}

/// Sets the active UV channel in [`UvEditorState`] (view state; adds no undo entry).
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`].
pub fn select_channel(world: &mut World, channel: usize) -> Result<usize, UvError> {
    let doc = world
        .get_resource::<ModelingDocument>()
        .ok_or_else(UvError::no_document)?;
    let count = doc.uv_channel_count();
    if channel >= count {
        return Err(UvError::invalid_channel(channel, count));
    }
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.active_channel = channel;
    state.selection.clear();
    Ok(channel)
}

/// Toggles live UV checker preview on the 3D modeling preview mesh (view state; no undo entry).
///
/// # Errors
///
/// [`codes::INVALID_INPUT`] when `tiles` is provided and not finite or out of range.
pub fn set_checker_preview(
    world: &mut World,
    enabled: bool,
    tiles: Option<f32>,
) -> Result<(bool, f32), UvError> {
    if let Some(t) = tiles
        && !(t.is_finite() && (MIN_CHECKER_TILES..=MAX_CHECKER_TILES).contains(&t))
    {
        return Err(UvError::invalid_input(format!(
            "checker_tiles {t} must be finite in {MIN_CHECKER_TILES}..={MAX_CHECKER_TILES}"
        )));
    }
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.checker_preview = enabled;
    if let Some(t) = tiles {
        state.checker_tiles = t;
    }
    Ok((state.checker_preview, state.checker_tiles))
}

/// Adds a new UV channel to the open document as one undo step and selects it as active.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::LIMIT_REACHED`] when already at `MAX_UV_CHANNELS`,
/// [`codes::INVALID_INPUT`] when `init` cannot unwrap an empty mesh.
pub fn add_channel(world: &mut World, init: UvChannelInit) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let count = uv_data.channel_count(&mesh);
    if count >= MAX_UV_CHANNELS {
        return Err(UvError::limit_reached(format!(
            "document already has the maximum {MAX_UV_CHANNELS} UV channels"
        )));
    }
    let new_index = count;
    let mut next_mesh = mesh;
    let mut next_uv = uv_data;
    let zeros = vec![[0.0, 0.0]; next_mesh.positions.len()];
    if new_index == 0 {
        next_mesh.uvs = zeros;
    } else {
        next_uv.extra_channels.push(zeros);
    }
    let (final_mesh, final_uv) = match init {
        UvChannelInit::Zero => (next_mesh, next_uv),
        UvChannelInit::Box => ops::run_box_project_channel(&next_mesh, &next_uv, new_index)?,
        UvChannelInit::Unwrap => {
            let (m, u, _) = ops::run_auto_unwrap(
                &next_mesh,
                &next_uv,
                new_index,
                UnwrapMethod::AngleBased,
                DEFAULT_UNWRAP_ANGLE_DEG,
                DEFAULT_UV_MARGIN,
            )?;
            (m, u)
        }
    };
    crate::modeling::commit_with_uv(
        world,
        format!("add UV channel {new_index}"),
        final_mesh,
        final_uv,
        selection,
        None,
    );
    world
        .get_resource_or_insert_with(UvEditorState::default)
        .active_channel = new_index;
    Ok(new_index)
}

/// Copies an existing UV channel `source` into a new channel at the end as one undo step and
/// selects the copy as active.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`], [`codes::LIMIT_REACHED`].
pub fn copy_channel(world: &mut World, source: Option<usize>) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let src = resolve_channel(world, source)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let count = uv_data.channel_count(&mesh);
    if count >= MAX_UV_CHANNELS {
        return Err(UvError::limit_reached(format!(
            "document already has the maximum {MAX_UV_CHANNELS} UV channels"
        )));
    }
    let copied = uv_data
        .channel(&mesh, src)
        .ok_or_else(|| UvError::invalid_channel(src, count))?
        .to_vec();
    let new_index = count;
    let mut next_uv = uv_data;
    next_uv.extra_channels.push(copied);
    crate::modeling::commit_with_uv(
        world,
        format!("copy UV channel {src} to {new_index}"),
        mesh,
        next_uv,
        selection,
        None,
    );
    world
        .get_resource_or_insert_with(UvEditorState::default)
        .active_channel = new_index;
    Ok(new_index)
}

/// Deletes UV channel `channel` as one undo step (shifting higher channels down) and returns the
/// remaining channel count. Deleting channel 0 (the render channel) is refused.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`].
pub fn delete_channel(world: &mut World, channel: Option<usize>) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let idx = resolve_channel(world, channel)?;
    if idx == 0 {
        return Err(UvError::new(
            codes::INVALID_CHANNEL,
            "UV channel 0 is the render channel and cannot be deleted",
        ));
    }
    let (mesh, mut uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    uv_data.extra_channels.remove(idx - 1);
    let remaining = uv_data.channel_count(&mesh);
    crate::modeling::commit_with_uv(
        world,
        format!("delete UV channel {idx}"),
        mesh,
        uv_data,
        selection,
        None,
    );
    clamp_active_channel(world);
    if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
        state.selection.clear();
    }
    Ok(remaining)
}

/// Swaps UV channel `channel` with channel 0 (making `channel` the render channel) as one undo
/// step, and selects channel 0 as active.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`].
pub fn set_render_channel(world: &mut World, channel: usize) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let idx = resolve_channel(world, Some(channel))?;
    if idx == 0 {
        world
            .get_resource_or_insert_with(UvEditorState::default)
            .active_channel = 0;
        return Ok(0);
    }
    let (mut mesh, mut uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    std::mem::swap(&mut mesh.uvs, &mut uv_data.extra_channels[idx - 1]);
    crate::modeling::commit_with_uv(
        world,
        format!("set UV channel {idx} as render channel"),
        mesh,
        uv_data,
        selection,
        None,
    );
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.active_channel = 0;
    state.selection.clear();
    Ok(0)
}

/// Marks `edges` (or the modeling document's selected edges when `None`) as UV seams in one undo
/// step; returns the total seam count.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::BAD_SELECTION`].
pub fn mark_seams(world: &mut World, edges: Option<&[(u32, u32)]>) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let (mesh, mut uv_data, selection, conn) = {
        let mut doc = world
            .get_resource_mut::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        let conn = doc.connectivity()?;
        (
            doc.mesh().clone(),
            doc.uv_data().clone(),
            doc.selection.clone(),
            conn,
        )
    };
    let raw: Vec<(u32, u32)> = match edges {
        Some(list) => list.to_vec(),
        None => selection.edges.iter().copied().collect(),
    };
    if raw.is_empty() {
        return Err(UvError::bad_selection(
            "no edges given or selected to mark as seams",
        ));
    }
    let canonical = ops::canonicalize_edges(&mesh, &conn, &raw)?;
    let added = canonical.len();
    for e in canonical {
        uv_data.seams.insert(e);
    }
    let count = uv_data.seams.len();
    crate::modeling::commit_with_uv(
        world,
        format!("mark UV seams ×{added}"),
        mesh,
        uv_data,
        selection,
        None,
    );
    Ok(count)
}

/// Clears `edges` from the seam set (or every seam when `all` is true) in one undo step; returns
/// the remaining seam count.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::BAD_SELECTION`].
pub fn clear_seams(world: &mut World, edges: Option<&[(u32, u32)]>, all: bool) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let (mesh, mut uv_data, selection, conn) = {
        let mut doc = world
            .get_resource_mut::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        let conn = doc.connectivity()?;
        (
            doc.mesh().clone(),
            doc.uv_data().clone(),
            doc.selection.clone(),
            conn,
        )
    };
    if all {
        uv_data.seams.clear();
        crate::modeling::commit_with_uv(
            world,
            "clear all UV seams".to_owned(),
            mesh,
            uv_data,
            selection,
            None,
        );
        return Ok(0);
    }
    let raw: Vec<(u32, u32)> = match edges {
        Some(list) => list.to_vec(),
        None => selection.edges.iter().copied().collect(),
    };
    if raw.is_empty() {
        return Err(UvError::bad_selection(
            "no edges given or selected to clear seams",
        ));
    }
    let canonical = ops::canonicalize_edges(&mesh, &conn, &raw)?;
    let removed = canonical.len();
    for e in canonical {
        uv_data.seams.remove(&e);
    }
    let count = uv_data.seams.len();
    crate::modeling::commit_with_uv(
        world,
        format!("clear UV seams ×{removed}"),
        mesh,
        uv_data,
        selection,
        None,
    );
    Ok(count)
}

/// Detects seam edges from the active channel's existing UV island boundaries and stores them on
/// the document in one undo step; returns the total seam count.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`].
pub fn seams_from_islands(world: &mut World, channel: Option<usize>) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, mut uv_data, selection, conn) = {
        let mut doc = world
            .get_resource_mut::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        let conn = doc.connectivity()?;
        (
            doc.mesh().clone(),
            doc.uv_data().clone(),
            doc.selection.clone(),
            conn,
        )
    };
    let uvs = uv_data
        .channel(&mesh, ch)
        .ok_or_else(|| UvError::invalid_channel(ch, uv_data.channel_count(&mesh)))?;
    let detected = ops::compute_seams_from_islands(&mesh, &conn, uvs);
    uv_data.seams.extend(detected);
    let count = uv_data.seams.len();
    crate::modeling::commit_with_uv(
        world,
        format!("mark seams from UV channel {ch} islands"),
        mesh,
        uv_data,
        selection,
        None,
    );
    Ok(count)
}

/// Automatically unwraps `channel` (default: active channel, creating channel 0 if the mesh has
/// none) respecting marked seams and packs the resulting islands into `[0, 1]^2` as one undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`], [`codes::INVALID_INPUT`],
/// [`codes::LIMIT_REACHED`].
pub fn auto_unwrap(
    world: &mut World,
    channel: Option<usize>,
    method: UnwrapMethod,
    angle_limit_deg: f32,
    margin: f32,
) -> Result<UnwrapReport, UvError> {
    ensure_editable(world)?;
    let (mut mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let target_ch = if uv_data.channel_count(&mesh) == 0 && channel.unwrap_or(0) == 0 {
        mesh.uvs = vec![[0.0, 0.0]; mesh.positions.len()];
        0
    } else {
        resolve_channel(world, channel)?
    };
    let (next_mesh, next_uv, report) =
        ops::run_auto_unwrap(&mesh, &uv_data, target_ch, method, angle_limit_deg, margin)?;
    crate::modeling::commit_with_uv(
        world,
        format!("auto unwrap UV channel {target_ch}"),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
        state.selection.clear();
    }
    Ok(report)
}

/// Packs UV islands of `channel` into `[0, 1]^2` with `margin`, optional rotation and texel
/// density equalization, as one undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`], [`codes::BAD_SELECTION`],
/// [`codes::INVALID_INPUT`], [`codes::LIMIT_REACHED`].
pub fn pack(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
    margin: f32,
    rotate: bool,
    rescale: bool,
) -> Result<PackReport, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, report) = ops::run_pack_islands(
        &mesh,
        &uv_data,
        ch,
        islands,
        ops::PackOptions {
            margin,
            rotate,
            rescale,
            bounds: [0.0, 0.0, 1.0, 1.0],
        },
    )?;
    crate::modeling::commit_with_uv(
        world,
        format!("pack UV channel {ch} ({} islands)", report.islands),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(report)
}

/// Aligns selected (or specified) UV islands in `channel` as one undo step; returns the number of
/// islands affected.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`], [`codes::BAD_SELECTION`],
/// [`codes::LIMIT_REACHED`].
pub fn align(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
    mode: UvAlign,
    to_bounds: bool,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let selected: Option<Vec<usize>> = islands.map(<[usize]>::to_vec).or_else(|| {
        world.get_resource::<UvEditorState>().and_then(|s| {
            (!s.selection.islands.is_empty()).then(|| s.selection.islands.iter().copied().collect())
        })
    });
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, moved) =
        ops::run_align_islands(&mesh, &uv_data, ch, selected.as_deref(), mode, to_bounds)?;
    crate::modeling::commit_with_uv(
        world,
        format!("align UV islands ×{moved}"),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(moved)
}

/// Distributes at least 3 UV islands evenly in `channel` as one undo step; returns the number of
/// islands distributed.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`], [`codes::BAD_SELECTION`],
/// [`codes::LIMIT_REACHED`].
pub fn distribute(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
    mode: UvDistribute,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let selected: Option<Vec<usize>> = islands.map(<[usize]>::to_vec).or_else(|| {
        world.get_resource::<UvEditorState>().and_then(|s| {
            (!s.selection.islands.is_empty()).then(|| s.selection.islands.iter().copied().collect())
        })
    });
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, moved) =
        ops::run_distribute_islands(&mesh, &uv_data, ch, selected.as_deref(), mode)?;
    crate::modeling::commit_with_uv(
        world,
        format!("distribute UV islands ×{moved}"),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(moved)
}

/// Applies a 2D translate/rotate/scale transform to target UV islands or vertices in `channel` as
/// one undo step (coalescing consecutive edits that share `drag_id`); returns the vertex count
/// transformed.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`], [`codes::BAD_SELECTION`],
/// [`codes::INVALID_INPUT`], [`codes::LIMIT_REACHED`].
pub fn transform(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
    vertices: Option<&[u32]>,
    params: UvTransformParams,
    drag_id: Option<u64>,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, count) = if let Some(verts) = vertices {
        ops::run_transform_uv_vertices(&mesh, &uv_data, ch, verts, params)?
    } else if let Some(isls) = islands {
        ops::run_transform_uv_islands(&mesh, &uv_data, ch, isls, params)?
    } else {
        let state = world.get_resource::<UvEditorState>().cloned().unwrap_or_default();
        if !state.selection.islands.is_empty() {
            let isls: Vec<usize> = state.selection.islands.iter().copied().collect();
            ops::run_transform_uv_islands(&mesh, &uv_data, ch, &isls, params)?
        } else if !state.selection.vertices.is_empty() {
            let verts: Vec<u32> = state.selection.vertices.iter().copied().collect();
            ops::run_transform_uv_vertices(&mesh, &uv_data, ch, &verts, params)?
        } else {
            return Err(UvError::bad_selection(
                "no UV islands or vertices given or selected to transform",
            ));
        }
    };
    crate::modeling::commit_with_uv(
        world,
        format!("transform UV ×{count}"),
        next_mesh,
        next_uv,
        selection,
        drag_id,
    );
    Ok(count)
}

/// Directly sets explicit `[u, v]` coordinates on `vertices` (or all vertices when `None`) in
/// `channel` as one undo step; returns the number of vertices updated.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`], [`codes::BAD_SELECTION`],
/// [`codes::INVALID_INPUT`].
pub fn set_uvs(
    world: &mut World,
    channel: Option<usize>,
    vertices: Option<&[u32]>,
    uvs: &[[f32; 2]],
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    if uvs.iter().flatten().any(|v| !v.is_finite()) {
        return Err(UvError::invalid_input("UV coordinates must be finite"));
    }
    let (mut mesh, mut uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let n = mesh.positions.len();
    let total_channels = 1 + uv_data.extra_channels.len();
    let target: &mut Vec<[f32; 2]> = if ch == 0 {
        &mut mesh.uvs
    } else {
        uv_data
            .extra_channels
            .get_mut(ch - 1)
            .ok_or_else(|| UvError::invalid_channel(ch, total_channels))?
    };
    let updated = match vertices {
        Some(indices) => {
            if indices.is_empty() {
                return Err(UvError::bad_selection("vertices list is empty"));
            }
            if indices.len() != uvs.len() {
                return Err(UvError::invalid_input(format!(
                    "uvs has {} entries for {} vertices",
                    uvs.len(),
                    indices.len()
                )));
            }
            for (&vi, &uv) in indices.iter().zip(uvs.iter()) {
                let idx = vi as usize;
                if idx >= n {
                    return Err(UvError::bad_selection(format!(
                        "vertex {vi} is out of range (0..{n})"
                    )));
                }
                target[idx] = uv;
            }
            indices.len()
        }
        None => {
            if uvs.len() != n {
                return Err(UvError::invalid_input(format!(
                    "uvs has {} entries for {} mesh vertices",
                    uvs.len(),
                    n
                )));
            }
            target.clone_from_slice(uvs);
            n
        }
    };
    crate::modeling::commit_with_uv(
        world,
        format!("set UV channel {ch} ×{updated}"),
        mesh,
        uv_data,
        selection,
        None,
    );
    Ok(updated)
}

/// Validates a project-relative `.model.ron` path inside `assets/`.
pub fn check_model_ron_path(path: &str) -> Result<(), UvError> {
    if path.trim().is_empty() || path.chars().any(char::is_control) {
        return Err(UvError::invalid_input(
            "model document path is blank or has control characters",
        ));
    }
    let inside = path.starts_with("assets/")
        && !path.contains('\\')
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..");
    if !inside {
        return Err(UvError::invalid_input(format!(
            "`{path}` must be a relative path inside `assets/`"
        )));
    }
    if !path.ends_with(MODELING_DOCUMENT_SUFFIX) {
        return Err(UvError::invalid_input(format!(
            "`{path}` must end with `{MODELING_DOCUMENT_SUFFIX}`"
        )));
    }
    Ok(())
}

/// Saves the open modeling document to `relative_path` (under `assets/`, ending in `.model.ron`)
/// atomically in `modeling-document` v2 format (persisting UV0, every extra UV channel and
/// canonical seam edges). Saving is not an edit and adds no undo entry.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_INPUT`], [`codes::IO_ERROR`].
pub fn save_model_ron(
    world: &mut World,
    relative_path: &str,
    resolved: &Path,
) -> Result<SaveModelRonReport, UvError> {
    check_model_ron_path(relative_path)?;
    let (file, total_channels) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.to_file(), doc.uv_channel_count())
    };
    let ron_text = file
        .to_ron()
        .map_err(|e| UvError::new(codes::IO_ERROR, e.to_string()))?;
    if let Some(parent) = resolved.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| UvError::new(codes::IO_ERROR, format!("{relative_path}: {e}")))?;
    }
    crate::atomic_write::write_atomic(resolved, ron_text.as_bytes())
        .map_err(|e| UvError::new(codes::IO_ERROR, format!("{relative_path}: {e}")))?;
    if let Some(mut doc) = world.get_resource_mut::<ModelingDocument>() {
        doc.set_document_path(Some(relative_path.to_owned()));
        doc.mark_saved();
    }
    Ok(SaveModelRonReport {
        path: relative_path.to_owned(),
        format_version: file.format_version,
        saved_channels: total_channels,
        extra_channels_omitted: 0,
    })
}

/// Connectivity helper re-exported for callers that want deterministic welded edge lookup.
pub fn document_connectivity(mesh: &EditMesh) -> Result<edit::Connectivity, UvError> {
    edit::connectivity(mesh).map_err(|e| UvError::from(ModelingError::from(e)))
}

// ---------------------------------------------------------------------------------------------
// Extended part-b world actions (cut/sew, split/bowties, unwrap, project, extended pack, open)

fn ensure_editable(world: &World) -> Result<(), UvError> {
    if world.get_resource::<UvEditorState>().is_some_and(|s| s.read_only) {
        return Err(UvError::read_only());
    }
    Ok(())
}

/// Synchronizes the 2D UV selection from the 3D [`ModelingDocument::selection`] so picking a face,
/// edge or vertex in 3D selects its UV counterpart.
pub fn sync_selection_from_3d(world: &mut World) {
    let Some(doc) = world.get_resource::<ModelingDocument>() else {
        return;
    };
    let faces = doc.selection.faces.clone();
    let edges = doc.selection.edges.clone();
    let verts = doc.selection.vertices.clone();
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.selection.triangles = faces;
    state.selection.edges = edges;
    state.selection.vertices = verts;
}

/// Synchronizes the 3D [`ModelingDocument::selection`] from the 2D [`UvEditorState::selection`].
pub fn sync_selection_to_3d(world: &mut World) {
    let Some(state) = world.get_resource::<UvEditorState>().cloned() else {
        return;
    };
    let Some(mut doc) = world.get_resource_mut::<ModelingDocument>() else {
        return;
    };
    doc.selection.faces = state.selection.triangles;
    doc.selection.edges = state.selection.edges;
    doc.selection.vertices = state.selection.vertices;
}

/// Cuts along `edges` (or selected edges when `None`) in `channel` as one undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::LIMIT_REACHED`].
pub fn cut_seams(
    world: &mut World,
    channel: Option<usize>,
    edges: Option<&[(u32, u32)]>,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let raw: Vec<(u32, u32)> = match edges {
        Some(list) => list.to_vec(),
        None => {
            let from_uv: Vec<(u32, u32)> = world
                .get_resource::<UvEditorState>()
                .map(|s| s.selection.edges.iter().copied().collect())
                .unwrap_or_default();
            if !from_uv.is_empty() {
                from_uv
            } else {
                selection.edges.iter().copied().collect()
            }
        }
    };
    let (next_mesh, next_uv, islands) = tools::run_cut_seams(&mesh, &uv_data, ch, &raw)?;
    crate::modeling::commit_with_uv(
        world,
        format!("cut UV seams ×{}", raw.len()),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(islands)
}

/// Sews `edges` (or selected edges when `None`) in `channel` as one undo step. When no edge is
/// sewable (border, non-manifold or already joined), records a warning and leaves the document
/// untouched (no undo entry).
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::LIMIT_REACHED`].
pub fn sew_seams(
    world: &mut World,
    channel: Option<usize>,
    edges: Option<&[(u32, u32)]>,
) -> Result<SewReport, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let raw: Vec<(u32, u32)> = match edges {
        Some(list) => list.to_vec(),
        None => {
            let from_uv: Vec<(u32, u32)> = world
                .get_resource::<UvEditorState>()
                .map(|s| s.selection.edges.iter().copied().collect())
                .unwrap_or_default();
            if !from_uv.is_empty() {
                from_uv
            } else {
                selection.edges.iter().copied().collect()
            }
        }
    };
    let (next_mesh, next_uv, report) = tools::run_sew_seams(&mesh, &uv_data, ch, &raw)?;
    if !report.warnings.is_empty() {
        world
            .get_resource_or_insert_with(UvEditorState::default)
            .last_warning = Some(report.warnings.join("; "));
    }
    if report.sewn_edges > 0 {
        crate::modeling::commit_with_uv(
            world,
            format!("sew UV seams ×{}", report.sewn_edges),
            next_mesh,
            next_uv,
            selection,
            None,
        );
    }
    Ok(report)
}

/// Splits selected (or specified) triangles out into their own UV island(s) as one undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::LIMIT_REACHED`].
pub fn split_triangles(
    world: &mut World,
    channel: Option<usize>,
    triangles: Option<&[u32]>,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let raw: Vec<u32> = match triangles {
        Some(list) => list.to_vec(),
        None => {
            let from_uv: Vec<u32> = world
                .get_resource::<UvEditorState>()
                .map(|s| s.selection.triangles.iter().copied().collect())
                .unwrap_or_default();
            if !from_uv.is_empty() {
                from_uv
            } else {
                selection.faces.iter().copied().collect()
            }
        }
    };
    let (next_mesh, next_uv, islands) = tools::run_split_triangles(&mesh, &uv_data, ch, &raw)?;
    crate::modeling::commit_with_uv(
        world,
        format!("split UV triangles ×{}", raw.len()),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(islands)
}

/// Splits every bowtie vertex in selected (or all) UV islands as one undo step; returns the count
/// of bowtie vertices split.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::LIMIT_REACHED`].
pub fn split_bowties(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let selected: Option<Vec<usize>> = islands.map(<[usize]>::to_vec).or_else(|| {
        world.get_resource::<UvEditorState>().and_then(|s| {
            (!s.selection.islands.is_empty()).then(|| s.selection.islands.iter().copied().collect())
        })
    });
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, resolved) = tools::run_split_bowties(&mesh, &uv_data, ch, selected.as_deref())?;
    if resolved > 0 {
        crate::modeling::commit_with_uv(
            world,
            format!("split UV bowties ×{resolved}"),
            next_mesh,
            next_uv,
            selection,
            None,
        );
    }
    Ok(resolved)
}

/// Re-flattens selected (or all) UV islands in `channel` while keeping current seams intact,
/// preserving island area and position, as one undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::LIMIT_REACHED`].
pub fn unwrap_islands(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
    method: UnwrapMethod,
) -> Result<UnwrapIslandsReport, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let selected: Option<Vec<usize>> = islands.map(<[usize]>::to_vec).or_else(|| {
        world.get_resource::<UvEditorState>().and_then(|s| {
            (!s.selection.islands.is_empty()).then(|| s.selection.islands.iter().copied().collect())
        })
    });
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, report) =
        tools::run_unwrap_islands(&mesh, &uv_data, ch, selected.as_deref(), method)?;
    crate::modeling::commit_with_uv(
        world,
        format!("unwrap UV islands ×{}", report.islands),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(report)
}

/// Projects `triangles` (or selected triangles / whole mesh) in `channel` using planar, box or
/// cylinder projection as one undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::LIMIT_REACHED`].
pub fn project(
    world: &mut World,
    channel: Option<usize>,
    triangles: Option<&[u32]>,
    mode: UvProjectMode,
    fit: bool,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let selected: Option<Vec<u32>> = triangles.map(<[u32]>::to_vec).or_else(|| {
        world.get_resource::<UvEditorState>().and_then(|s| {
            (!s.selection.triangles.is_empty()).then(|| s.selection.triangles.iter().copied().collect())
        })
    });
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, count) =
        tools::run_project(&mesh, &uv_data, ch, selected.as_deref(), mode, fit)?;
    crate::modeling::commit_with_uv(
        world,
        format!("project UV ({}) ×{count}", mode.id()),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(count)
}

/// Runs extended packing (`Repack`, `Fit` or `Stack`) on `channel` as one undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::INVALID_INPUT`], [`codes::LIMIT_REACHED`].
pub fn pack_extended(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
    options: PackExtendedOptions,
) -> Result<PackExtendedReport, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let selected: Option<Vec<usize>> = islands.map(<[usize]>::to_vec).or_else(|| {
        world.get_resource::<UvEditorState>().and_then(|s| {
            (!s.selection.islands.is_empty()).then(|| s.selection.islands.iter().copied().collect())
        })
    });
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, report) =
        tools::run_pack_mode(&mesh, &uv_data, ch, selected.as_deref(), options)?;
    if let Some(ref warn) = report.tangent_flip_warning {
        world
            .get_resource_or_insert_with(UvEditorState::default)
            .last_warning = Some(warn.clone());
    }
    crate::modeling::commit_with_uv(
        world,
        format!("pack UV ({}) ×{}", options.mode.id(), report.report.islands),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(report)
}

/// Options bundling pivot mode, relative/absolute positioning and undo drag coalescing for
/// [`transform_with_pivot`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UvTransformOptions {
    /// Affine transform values.
    pub params: UvTransformParams,
    /// Pivot rule.
    pub pivot_mode: UvPivotMode,
    /// When true, `params.translate` sets the target pivot location directly.
    pub absolute: bool,
    /// Optional drag id for coalescing continuous interactive drags into one undo entry.
    pub drag_id: Option<u64>,
}

/// Applies a numeric UV transform with explicit pivot mode and relative/absolute semantics as one
/// undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::INVALID_INPUT`], [`codes::LIMIT_REACHED`].
pub fn transform_with_pivot(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
    vertices: Option<&[u32]>,
    options: UvTransformOptions,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (sel_islands, sel_verts) = if islands.is_some() || vertices.is_some() {
        (islands.map(<[usize]>::to_vec), vertices.map(<[u32]>::to_vec))
    } else {
        let state = world.get_resource::<UvEditorState>().cloned().unwrap_or_default();
        if !state.selection.islands.is_empty() {
            (Some(state.selection.islands.iter().copied().collect()), None)
        } else if !state.selection.vertices.is_empty() {
            (None, Some(state.selection.vertices.iter().copied().collect()))
        } else {
            return Err(UvError::bad_selection(
                "no UV islands or vertices selected to transform",
            ));
        }
    };
    let (next_mesh, next_uv, count) = tools::run_transform_with_pivot(
        &mesh,
        &uv_data,
        ch,
        sel_islands.as_deref(),
        sel_verts.as_deref(),
        options,
    )?;
    crate::modeling::commit_with_uv(
        world,
        format!("transform UV ×{count}"),
        next_mesh,
        next_uv,
        selection,
        options.drag_id,
    );
    Ok(count)
}

/// Aligns selected vertices or islands using `anchor` as one undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`], [`codes::LIMIT_REACHED`].
pub fn align_with_anchor(
    world: &mut World,
    channel: Option<usize>,
    islands: Option<&[usize]>,
    vertices: Option<&[u32]>,
    mode: UvAlign,
    anchor: UvAlignAnchor,
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let sel_islands = islands.map(<[usize]>::to_vec).or_else(|| {
        world.get_resource::<UvEditorState>().and_then(|s| {
            (!s.selection.islands.is_empty()).then(|| s.selection.islands.iter().copied().collect())
        })
    });
    let (next_mesh, next_uv, moved) = tools::run_align_with_anchor(
        &mesh,
        &uv_data,
        ch,
        sel_islands.as_deref(),
        vertices,
        mode,
        anchor,
    )?;
    crate::modeling::commit_with_uv(
        world,
        format!("align UV ×{moved}"),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(moved)
}

/// Straightens and evenly distributes an ordered list of UV vertices along their endpoints as one
/// undo step.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::READ_ONLY`], [`codes::INVALID_CHANNEL`],
/// [`codes::BAD_SELECTION`].
pub fn straighten_vertices(
    world: &mut World,
    channel: Option<usize>,
    vertices: &[u32],
) -> Result<usize, UvError> {
    ensure_editable(world)?;
    let ch = resolve_channel(world, channel)?;
    let (mesh, uv_data, selection) = {
        let doc = world
            .get_resource::<ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        (doc.mesh().clone(), doc.uv_data().clone(), doc.selection.clone())
    };
    let (next_mesh, next_uv, count) = tools::run_straighten_uv_vertices(&mesh, &uv_data, ch, vertices)?;
    crate::modeling::commit_with_uv(
        world,
        format!("straighten UV loop ×{count}"),
        next_mesh,
        next_uv,
        selection,
        None,
    );
    Ok(count)
}

/// Opens a `.model.ron` file into [`ModelingDocument`], records its project-relative path, opens
/// the UV editor panel and marks it editable.
///
/// # Errors
///
/// [`codes::INVALID_INPUT`], [`codes::IO_ERROR`].
pub fn open_model_document(
    world: &mut World,
    relative_path: &str,
    resolved: &Path,
) -> Result<usize, UvError> {
    check_model_ron_path(relative_path)?;
    let mut doc = ModelingDocument::open(resolved).map_err(|e| UvError::new(codes::IO_ERROR, e.message))?;
    doc.set_document_path(Some(relative_path.to_owned()));
    let channels = doc.uv_channel_count();
    crate::modeling::open_document(world, doc);
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.open = true;
    state.read_only = false;
    state.read_only_source_asset = None;
    state.active_channel = 0;
    state.last_error = None;
    state.last_warning = None;
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::UvEditor),
    );
    Ok(channels)
}

/// Opens an imported glTF/GLB mesh asset read-only in the UV editor (with conversion to an
/// editable model document available via [`convert_readonly_to_model`]).
///
/// # Errors
///
/// [`codes::INVALID_INPUT`], [`codes::IO_ERROR`].
pub fn open_readonly_mesh_asset(
    world: &mut World,
    relative_asset: &str,
    resolved: &Path,
) -> Result<usize, UvError> {
    let (file, extra_uvs) =
        regia_asset_pipeline::modeling_document::seed_from_gltf_with_uv_channels(relative_asset, resolved)
            .map_err(|e| UvError::new(codes::IO_ERROR, e.to_string()))?;
    let doc = ModelingDocument::from_file_with_uv(file, extra_uvs)
        .map_err(|e| UvError::new(codes::INVALID_INPUT, e.message))?;
    let channels = doc.uv_channel_count();
    crate::modeling::open_document(world, doc);
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.open = true;
    state.read_only = true;
    state.read_only_source_asset = Some(relative_asset.to_owned());
    state.active_channel = 0;
    state.last_error = None;
    state.last_warning = None;
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::UvEditor),
    );
    Ok(channels)
}

/// Converts a read-only imported mesh currently open in the UV editor into an editable model
/// document (ready to edit and save to `.model.ron`).
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`].
pub fn convert_readonly_to_model(world: &mut World) -> Result<(), UvError> {
    if !world.contains_resource::<ModelingDocument>() {
        return Err(UvError::no_document());
    }
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.read_only = false;
    state.read_only_source_asset = None;
    state.last_error = None;
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Document autosave / Save all integration (`crate::doc_autosave`)

/// Document autosave kind name for the open `.model.ron` document.
pub const MODEL_DOC_KIND: &str = "model";

/// Document autosave provider so unsaved UV and modeling edits participate in the Save all dialog.
pub const MODEL_AUTOSAVE_PROVIDER: crate::doc_autosave::DocProvider = crate::doc_autosave::DocProvider {
    kind: MODEL_DOC_KIND,
    dirty: model_autosave_dirty,
    snapshot: model_autosave_snapshot,
    restore: model_autosave_restore,
};

fn model_doc_key(world: &World, doc: &ModelingDocument) -> crate::doc_autosave::DocKey {
    let original = doc.document_path().map(|rel| {
        world
            .get_resource::<crate::agent_ext::EditorProject>()
            .and_then(|p| p.root.as_ref())
            .map_or_else(|| std::path::PathBuf::from(rel), |root| root.join(rel))
    });
    crate::doc_autosave::DocKey::new(MODEL_DOC_KIND, original.as_deref())
}

/// The open modeling document, clean or dirty (`editor.documents`).
pub(crate) const MODEL_OPEN: crate::doc_autosave::OpenProvider = crate::doc_autosave::OpenProvider {
    kind: MODEL_DOC_KIND,
    open: model_open,
    file_text: None,
};

fn model_open(world: &World) -> Vec<crate::doc_autosave::OpenDoc> {
    world
        .get_resource::<ModelingDocument>()
        .map(|doc| crate::doc_autosave::OpenDoc {
            key: model_doc_key(world, doc),
            session: None,
        })
        .into_iter()
        .collect()
}

fn model_autosave_dirty(world: &World) -> Vec<crate::doc_autosave::DocKey> {
    let Some(doc) = world.get_resource::<ModelingDocument>() else {
        return Vec::new();
    };
    if !doc.dirty() {
        return Vec::new();
    }
    vec![model_doc_key(world, doc)]
}

fn model_autosave_snapshot(world: &World) -> Vec<crate::doc_autosave::DocSnapshot> {
    let Some(doc) = world.get_resource::<ModelingDocument>() else {
        return Vec::new();
    };
    if !doc.dirty() {
        return Vec::new();
    }
    let Ok(text) = doc.to_file().to_ron() else {
        return Vec::new();
    };
    vec![crate::doc_autosave::DocSnapshot {
        key: model_doc_key(world, doc),
        bytes: text.into_bytes(),
    }]
}

fn model_autosave_restore(
    world: &mut World,
    key: &crate::doc_autosave::DocKey,
    bytes: &[u8],
) -> Result<(), String> {
    let text = std::str::from_utf8(bytes).map_err(|e| format!("not text: {e}"))?;
    let mut doc = ModelingDocument::from_ron(text).map_err(|e| e.message)?;
    if let Some(orig) = &key.original {
        let rel = world
            .get_resource::<crate::agent_ext::EditorProject>()
            .and_then(|p| p.root.as_ref())
            .and_then(|root| orig.strip_prefix(root).ok())
            .map(crate::content::slash_path)
            .unwrap_or_else(|| orig.to_string_lossy().into_owned());
        doc.set_document_path(Some(rel));
    }
    // The recovered mesh is not in its file yet.
    doc.mark_unsaved();
    crate::modeling::open_document(world, doc);
    Ok(())
}

/// Save hook called by the Save all dialog (`editor.save_all`) for a dirty `.model.ron` document.
pub fn model_save_hook(world: &mut World, _key: &crate::doc_autosave::DocKey) -> Result<(), String> {
    let relative = world
        .get_resource::<ModelingDocument>()
        .and_then(|d| d.document_path().map(str::to_owned))
        .ok_or_else(|| "model document has no saved .model.ron path yet".to_owned())?;
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or_else(|| "no open project root".to_owned())?;
    let resolved = root.join(&relative);
    save_model_ron(world, &relative, &resolved)
        .map(|_| ())
        .map_err(|e| e.message)
}
