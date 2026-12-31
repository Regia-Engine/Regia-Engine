// SPDX-License-Identifier: MPL-2.0
//! The 2D tab's **Tileset editor** section (`docs/specs/86-2d-toolkit.md` § 6, ADR-12838).
//!
//! - **Atlas.** One tileset's image cut into its cell grid. A click or Enter selects a tile; the
//!   arrow keys move the selection. Only the visible cells are drawn, so a large atlas costs the
//!   same per frame as a small one.
//! - **Tile.** The selected tile's data: class, collision kind, the collision, navigation and
//!   occlusion polygons (drawn and dragged on an enlarged copy of the tile, or typed point by
//!   point), typed custom properties, animation frames (a list, or a run of atlas cells), and the
//!   flipped or transposed alternatives.
//! - **Tileset from image.** Cut a picked or dropped image into a tileset: preview the grid (the
//!   guessed or typed margin and spacing, the cells with no visible pixel), then add it to the map
//!   or replace a tileset with it.
//!
//! Every data edit is one `edit_tile` or `edit_binding` call, so it is one command on the
//! global undo stack. A drag (a polygon point, a number) coalesces into one command that is sealed
//! when the drag ends. The selection, the forms and the preview are view state, off the stack.
//! Agents read and set that view state with `editor.tileset_editor`; the data methods are
//! `editor.tileset_tile_get`, `editor.tileset_tile_edit` and `editor.tileset_from_image`.

use std::path::{Path, PathBuf};

use regia_2d::tile_data::{
    TileAlternative, TilePolygon, TileShapeKind, is_reserved_key, tile_alternatives, tile_polygons,
};
use regia_2d::tilemap::{PropertyValue, TileCollision, TileDef, TileFrame, TilesetDef};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::tilemap_new::{BindingOp, MAX_NEW_TILE_SIDE, edit_binding, relative_path};
use super::tiles::{self, TileTextures};
use super::tileset_edit::{ImageSlice, ImageTileset, TileOp, edit_tile, load_rgba, tileset_from_image};
use super::{Brush2d, Mode2d, Mode2dError, bad, mode2d_error, param, resolve_path};
use crate::command::UndoStack;
use crate::theme::{self, ThemeTokens, Tone};
use crate::viewport_agent::Handler;

/// Side of an atlas cell, points (egui points, so `ui_scale` scales it).
const ATLAS_CELL: f32 = 32.0;
/// Gap between atlas cells, points.
const ATLAS_GAP: f32 = 2.0;
/// Height of the atlas before it scrolls, points.
const ATLAS_MAX_HEIGHT: f32 = 240.0;
/// Longest side of the shape canvas, points.
const CANVAS_SIDE: f32 = 192.0;
/// Radius of a polygon point handle, points.
const HANDLE_RADIUS: f32 = 4.0;
/// A press or click this close to a point handle or edge picks it, points.
const GRAB_RADIUS: f32 = 8.0;
/// Longest side of the cutter's preview, points.
const PREVIEW_SIDE: f32 = 256.0;
/// Duration of a frame added with **Add frame** when the list is empty, milliseconds.
const DEFAULT_FRAME_MS: u32 = 100;

/// The type a new custom property starts with.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PropertyKind {
    /// `true` or `false`.
    #[default]
    Bool,
    /// A 64-bit integer.
    Int,
    /// A 64-bit float.
    Float,
    /// Text.
    String,
    /// A `#rrggbb` or `#aarrggbb` color.
    Color,
    /// A path relative to the map.
    File,
    /// An object id of the map.
    Object,
}

impl PropertyKind {
    /// Every kind, in menu order.
    pub const ALL: [Self; 7] = [
        Self::Bool,
        Self::Int,
        Self::Float,
        Self::String,
        Self::Color,
        Self::File,
        Self::Object,
    ];

    /// The kind's name in menus and agent results (`bool`, `int`, `float`, `string`, `color`,
    /// `file`, `object`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bool => "bool",
            Self::Int => "int",
            Self::Float => "float",
            Self::String => "string",
            Self::Color => "color",
            Self::File => "file",
            Self::Object => "object",
        }
    }

    /// The kind of `value`.
    #[must_use]
    pub const fn of(value: &PropertyValue) -> Self {
        match value {
            PropertyValue::Bool(_) => Self::Bool,
            PropertyValue::Int(_) => Self::Int,
            PropertyValue::Float(_) => Self::Float,
            PropertyValue::String(_) => Self::String,
            PropertyValue::Color(_) => Self::Color,
            PropertyValue::File(_) => Self::File,
            PropertyValue::Object(_) => Self::Object,
        }
    }

    /// The value a new property of this kind starts with.
    #[must_use]
    pub fn initial(self) -> PropertyValue {
        match self {
            Self::Bool => PropertyValue::Bool(false),
            Self::Int => PropertyValue::Int(0),
            Self::Float => PropertyValue::Float(0.0),
            Self::String => PropertyValue::String(String::new()),
            Self::Color => PropertyValue::Color("#ffffffff".into()),
            Self::File => PropertyValue::File(String::new()),
            Self::Object => PropertyValue::Object(0),
        }
    }
}

/// The **Tileset from image** form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutForm {
    /// The image: project-relative or absolute.
    pub image: String,
    /// Cell size in pixels.
    pub tile_size: [u32; 2],
    /// Guess the margin and the spacing from the image (else use the typed ones).
    pub auto_grid: bool,
    /// Margin in pixels (used when `auto_grid` is off).
    pub margin: u32,
    /// Spacing in pixels (used when `auto_grid` is off).
    pub spacing: u32,
    /// A cell counts as non-empty when a pixel's alpha is above this.
    pub alpha_threshold: u8,
    /// End the tileset after its last non-empty cell.
    pub trim: bool,
    /// The tileset's name (empty: the image's file stem).
    pub name: String,
    /// Replace this tileset (by index) instead of adding a new one.
    pub replace: Option<usize>,
}

impl Default for CutForm {
    fn default() -> Self {
        Self {
            image: String::new(),
            tile_size: [16, 16],
            auto_grid: true,
            margin: 0,
            spacing: 0,
            alpha_threshold: 0,
            trim: false,
            name: String::new(),
            replace: None,
        }
    }
}

impl CutForm {
    /// The cut the form asks for.
    #[must_use]
    pub fn slice(&self) -> ImageSlice {
        ImageSlice {
            tile_size: self.tile_size,
            margin: (!self.auto_grid).then_some(self.margin),
            spacing: (!self.auto_grid).then_some(self.spacing),
            alpha_threshold: self.alpha_threshold,
            trim: self.trim,
        }
    }
}

/// What the cutter's last **Preview** found.
pub struct CutPreview {
    /// The form the preview was cut with (**Apply** refuses once the form differs).
    pub form: CutForm,
    /// The image file.
    pub image_path: PathBuf,
    /// The tileset and what the cut found.
    pub cut: ImageTileset,
    /// The decoded image, uploaded to `texture` on the next draw.
    pixels: Option<egui::ColorImage>,
    /// The image on the GPU.
    texture: Option<egui::TextureHandle>,
}

impl std::fmt::Debug for CutPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CutPreview")
            .field("form", &self.form)
            .field("image_path", &self.image_path)
            .field("cut", &self.cut)
            .finish_non_exhaustive()
    }
}

/// The state of the **Tileset editor** section (a world resource; view state only).
#[derive(Resource, Debug)]
pub struct TilesetEditor {
    /// The tileset the atlas shows (index into the map's tilesets).
    pub tileset: usize,
    /// The selected tile (local id).
    pub tile: Option<u32>,
    /// The atlas cell that takes the keyboard focus on the next draw, scrolled into view.
    pub focus: Option<u32>,
    /// The shape kind the canvas edits.
    pub shape: TileShapeKind,
    /// The polygon the canvas edits (index into the tile's polygons of `shape`).
    pub polygon: usize,
    /// The point of `polygon` a canvas drag holds.
    pub drag: Option<usize>,
    /// The key typed for **Add property**.
    pub new_key: String,
    /// The type picked for **Add property**.
    pub new_kind: PropertyKind,
    /// **Fill from atlas**: frames, duration of each (ms), atlas cells per frame row.
    pub grid: [u32; 3],
    /// The **Tileset from image** form.
    pub cut: CutForm,
    /// The cutter's last preview.
    pub preview: Option<CutPreview>,
    /// What the last edit did.
    pub status: Option<String>,
    /// The last failed action.
    pub error: Option<String>,
}

impl Default for TilesetEditor {
    fn default() -> Self {
        Self {
            tileset: 0,
            tile: None,
            focus: None,
            shape: TileShapeKind::Collision,
            polygon: 0,
            drag: None,
            new_key: String::new(),
            new_kind: PropertyKind::default(),
            grid: [4, DEFAULT_FRAME_MS, 4],
            cut: CutForm::default(),
            preview: None,
            status: None,
            error: None,
        }
    }
}

impl TilesetEditor {
    /// Selects local tile `tile` (`None` clears), resetting the canvas's polygon and drag.
    pub fn select(&mut self, tile: Option<u32>) {
        if self.tile != tile {
            self.polygon = 0;
            self.drag = None;
        }
        self.tile = tile;
    }
}

/// What a control asks for; applied after drawing, once per egui frame.
#[derive(Debug, Clone, PartialEq)]
pub enum EditorAction {
    /// Show tileset `.0` in the atlas.
    Tileset(usize),
    /// Select local tile `.0` and give its atlas cell the keyboard focus.
    Select(u32),
    /// The atlas cell asked for took the focus.
    Focused,
    /// Edit the selected tile; `coalesce` keeps the command open for the next edit of the same
    /// field (a drag), until [`EditorAction::Seal`].
    Edit {
        /// The tileset.
        tileset: usize,
        /// The local tile.
        tile: u32,
        /// The edit.
        op: TileOp,
        /// Merge with the open command of the same tile and field.
        coalesce: bool,
    },
    /// A drag ended: seal the open command.
    Seal,
    /// Edit shape kind `.0` on the canvas.
    Shape(TileShapeKind),
    /// Edit polygon `.0` on the canvas.
    Polygon(usize),
    /// A canvas drag took point `.0` (`None`: released).
    Drag(Option<usize>),
    /// Use the image at this path in the cutter (a pick or a drop).
    CutImage(PathBuf),
    /// Cut the form's image and keep the result as the preview.
    Preview,
    /// Bind the previewed tileset (add or replace).
    ApplyCut,
    /// Assign a picked scene/prefab file path (converted relative to the map folder) to a tile.
    SceneFile {
        /// The tileset index.
        tileset: usize,
        /// The local tile id.
        tile: u32,
        /// The picked file path.
        path: PathBuf,
    },
    /// Select raw GID `.0` as the active 2D tile brush (view state, off the undo stack).
    PaintTile(u32),
}

impl EditorAction {
    /// View-state bookkeeping: it neither reports nor clears an error.
    const fn silent(&self) -> bool {
        matches!(self, Self::Focused | Self::Drag(_) | Self::Seal)
    }
}

// ---- Pure helpers ---------------------------------------------------------------------------

/// The tile's rectangle as a polygon (tile pixels, clockwise from the top-left corner).
#[must_use]
pub fn full_tile_polygon(set: &TilesetDef) -> TilePolygon {
    let (w, h) = (set.tile_width as f32, set.tile_height as f32);
    vec![[0.0, 0.0], [w, 0.0], [w, h], [0.0, h]]
}

/// `polygon` with a point inserted halfway along its edge from point `after` to the next one.
#[must_use]
pub fn split_edge(polygon: &[[f32; 2]], after: usize) -> TilePolygon {
    let mut out = polygon.to_vec();
    if polygon.is_empty() {
        return out;
    }
    let a = polygon[after % polygon.len()];
    let b = polygon[(after + 1) % polygon.len()];
    out.insert(
        after % polygon.len() + 1,
        [(a[0] + b[0]) * 0.5, (a[1] + b[1]) * 0.5],
    );
    out
}

/// The edge of `polygon` (index of its first point) nearest to `p`, in tile pixels.
#[must_use]
pub fn nearest_edge(polygon: &[[f32; 2]], p: [f32; 2]) -> Option<usize> {
    let n = polygon.len();
    (0..n)
        .map(|i| (i, segment_distance(polygon[i], polygon[(i + 1) % n], p)))
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

fn segment_distance(a: [f32; 2], b: [f32; 2], p: [f32; 2]) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let len2 = dx * dx + dy * dy;
    let t = if len2 > 0.0 {
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len2).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let (qx, qy) = (a[0] + t * dx - p[0], a[1] + t * dy - p[1]);
    (qx * qx + qy * qy).sqrt()
}

/// A canvas position in tile pixels, snapped to whole pixels and kept inside the tile.
#[must_use]
pub fn snap_point(set: &TilesetDef, p: [f32; 2]) -> [f32; 2] {
    [
        p[0].round().clamp(0.0, set.tile_width as f32),
        p[1].round().clamp(0.0, set.tile_height as f32),
    ]
}

/// Every non-identity alternative, in menu order (`x`, `y`, `d`, `xy`, `xd`, `yd`, `xyd`).
#[must_use]
pub fn all_alternatives() -> Vec<TileAlternative> {
    ["x", "y", "d", "xy", "xd", "yd", "xyd"]
        .into_iter()
        .filter_map(TileAlternative::parse)
        .collect()
}

/// `list` with `alt` switched on or off, sorted and without repeats.
#[must_use]
pub fn toggle_alternative(list: &[TileAlternative], alt: TileAlternative, on: bool) -> Vec<TileAlternative> {
    let mut out: Vec<TileAlternative> = list.iter().copied().filter(|a| *a != alt).collect();
    if on {
        out.push(alt);
    }
    out.sort_unstable();
    out
}

/// The atlas cell the arrows move to from `local` (`columns` per row, clamped to `count`).
#[must_use]
pub fn atlas_step(local: u32, columns: u32, count: u32, key: egui::Key) -> Option<u32> {
    let columns = columns.max(1);
    match key {
        egui::Key::ArrowLeft => local.checked_sub(1),
        egui::Key::ArrowRight => local.checked_add(1).filter(|&t| t < count),
        egui::Key::ArrowUp => local.checked_sub(columns),
        egui::Key::ArrowDown => local.checked_add(columns).filter(|&t| t < count),
        egui::Key::Home => (count > 0).then_some(0),
        egui::Key::End => count.checked_sub(1),
        _ => None,
    }
}

/// The selected tile's definition (a blank one when it has no data).
fn tile_def(set: &TilesetDef, tile: u32) -> TileDef {
    set.tile(tile).cloned().unwrap_or(TileDef {
        id: tile,
        ..TileDef::default()
    })
}

fn project_root(world: &World) -> PathBuf {
    crate::mesh_source::project_root(world).unwrap_or_else(|| crate::agent_ext::agent_root(world))
}

/// The cutter's image path: absolute as typed, else under the project root.
fn resolve_image(world: &World, text: &str) -> PathBuf {
    let path = Path::new(text.trim());
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root(world).join(path)
    }
}

/// The text of the path a picker or a drop gave: project-relative when it is under the project.
fn image_text(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).map_or_else(
        |_| path.display().to_string(),
        |p| p.to_string_lossy().replace('\\', "/"),
    )
}

// ---- Applying actions ----------------------------------------------------------------------

/// Applies one action to the world and the section's state; the line it reports, if any.
///
/// # Errors
///
/// The reason the edit, the cut or the binding was refused.
pub fn apply(
    world: &mut World,
    state: &mut TilesetEditor,
    action: EditorAction,
) -> Result<Option<String>, String> {
    match action {
        EditorAction::Tileset(i) => {
            state.tileset = i;
            state.select(None);
            Ok(None)
        }
        EditorAction::Select(tile) => {
            state.select(Some(tile));
            state.focus = Some(tile);
            Ok(None)
        }
        EditorAction::Focused => {
            state.focus = None;
            Ok(None)
        }
        EditorAction::Edit {
            tileset,
            tile,
            op,
            coalesce,
        } => edit_tile(world, tileset, tile, &op, coalesce)
            .map(Some)
            .map_err(|e| e.to_string()),
        EditorAction::Seal => {
            if let Some(mut stack) = world.get_resource_mut::<UndoStack>() {
                stack.seal();
            }
            Ok(None)
        }
        EditorAction::Shape(kind) => {
            if state.shape != kind {
                state.shape = kind;
                state.polygon = 0;
                state.drag = None;
            }
            Ok(None)
        }
        EditorAction::Polygon(i) => {
            state.polygon = i;
            state.drag = None;
            Ok(None)
        }
        EditorAction::Drag(point) => {
            state.drag = point;
            if point.is_none()
                && let Some(mut stack) = world.get_resource_mut::<UndoStack>()
            {
                stack.seal();
            }
            Ok(None)
        }
        EditorAction::CutImage(path) => {
            state.cut.image = image_text(&project_root(world), &path);
            state.preview = None;
            Ok(None)
        }
        EditorAction::Preview => {
            let map_path = world
                .get_resource::<Mode2d>()
                .and_then(|m| m.doc.as_ref())
                .map(|d| d.path.clone())
                .ok_or_else(|| Mode2dError::NoMap.to_string())?;
            if state.cut.image.trim().is_empty() {
                return Err(tr!(
                    "ed-mode2d-tileset-editor-pick-image-first",
                    "pick an image first"
                ));
            }
            let image_path = resolve_image(world, &state.cut.image);
            let image = load_rgba(&image_path).map_err(|e| e.to_string())?;
            let name = Some(state.cut.name.trim()).filter(|n| !n.is_empty());
            let cut = tileset_from_image(&map_path, &image_path, &image, name, &state.cut.slice())
                .map_err(|e| e.to_string())?;
            let pixels = egui::ColorImage::from_rgba_unmultiplied(
                [image.width as usize, image.height as usize],
                &image.rgba8,
            );
            let line = tr!(
                "ed-mode2d-tileset-editor-preview-line",
                "{ $columns } x { $rows } cells, { $count } tiles, { $empty } empty (margin { $margin }, spacing { $spacing })",
                columns = cut.cells[0],
                rows = cut.cells[1],
                count = cut.tileset.tile_count,
                empty = cut.empty.len(),
                margin = cut.grid.margin,
                spacing = cut.grid.spacing
            );
            state.preview = Some(CutPreview {
                form: state.cut.clone(),
                image_path,
                cut,
                pixels: Some(pixels),
                texture: None,
            });
            Ok(Some(line))
        }
        EditorAction::ApplyCut => {
            let preview = state
                .preview
                .as_ref()
                .filter(|p| p.form == state.cut)
                .ok_or_else(|| tr!("ed-mode2d-tileset-editor-preview-first", "preview the cut first"))?;
            let op = match state.cut.replace {
                Some(i) => BindingOp::ReplaceTileset(i, preview.cut.tileset.clone()),
                None => BindingOp::AddTileset(preview.cut.tileset.clone()),
            };
            let done = edit_binding(world, &op).map_err(|e| e.to_string())?;
            let shown = world
                .get_resource::<Mode2d>()
                .and_then(|m| m.doc.as_ref())
                .map_or(0, |d| match state.cut.replace {
                    Some(i) => i,
                    None => d.map.tilesets.len().saturating_sub(1),
                });
            state.tileset = shown;
            state.select(None);
            state.preview = None;
            Ok(Some(done))
        }
        EditorAction::SceneFile { tileset, tile, path } => {
            let map_path = world
                .get_resource::<Mode2d>()
                .and_then(|m| m.doc.as_ref())
                .map(|d| d.path.clone())
                .ok_or_else(|| Mode2dError::NoMap.to_string())?;
            let map_dir = map_path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let rel = relative_path(map_dir, &path);
            edit_tile(world, tileset, tile, &TileOp::Scene(Some(rel)), false)
                .map(Some)
                .map_err(|e| e.to_string())
        }
        EditorAction::PaintTile(gid) => {
            if let Some(mut mode) = world.get_resource_mut::<Mode2d>() {
                mode.brush = Brush2d::Tile(gid);
            }
            Ok(None)
        }
    }
}

/// Applies the frame's actions (once per egui frame: the second pass of a frame sees the same
/// clicks).
fn run(ctx: &egui::Context, world: &mut World, state: &mut TilesetEditor, actions: Vec<EditorAction>) {
    if actions.is_empty()
        || !super::first_apply_this_frame(ctx, egui::Id::new("mode2d-tileset-editor-applied"))
    {
        return;
    }
    // If a tile is cleared in this frame's batch, drop any competing per-field edits for that
    // same tile (e.g. a deferred text-field commit triggered when clicking Clear tile) so the
    // clear stays one undo step and leaves every field empty.
    let cleared: std::collections::BTreeSet<(usize, u32)> = actions
        .iter()
        .filter_map(|a| match a {
            EditorAction::Edit {
                tileset,
                tile,
                op: TileOp::Clear,
                ..
            } => Some((*tileset, *tile)),
            _ => None,
        })
        .collect();
    for action in actions {
        if let EditorAction::Edit {
            tileset, tile, op, ..
        } = &action
            && !matches!(op, TileOp::Clear)
            && cleared.contains(&(*tileset, *tile))
        {
            continue;
        }
        let silent = action.silent();
        match apply(world, state, action) {
            Ok(line) if !silent => {
                state.error = None;
                if line.is_some() {
                    state.status = line;
                }
            }
            Ok(_) => {}
            Err(e) => state.error = Some(e),
        }
    }
}

// ---- Drawing --------------------------------------------------------------------------------

/// Count of the open map's painted scene tiles, kept from frame to frame by `SceneCountRevision`.
#[derive(Resource, Debug, Default)]
pub(crate) struct SceneTileCount {
    revision: Option<SceneCountRevision>,
    count: usize,
}

/// What moves when an edit can have changed the painted scene tiles: the open document, its
/// image generation (a reload of the same path moves it) and the undo history's revision (every
/// map edit is an undo entry, and undo and redo move it).
#[derive(Debug, Clone, PartialEq, Eq)]
struct SceneCountRevision {
    path: PathBuf,
    images: u64,
    history: u64,
}

/// The count for `revision`, computing it with `compute` only when the revision moved since the
/// last call. A stroke still being dragged is counted when it is pushed.
fn cached_scene_count(
    cache: &mut SceneTileCount,
    revision: SceneCountRevision,
    compute: impl FnOnce() -> usize,
) -> usize {
    if cache.revision.as_ref() != Some(&revision) {
        cache.count = compute();
        cache.revision = Some(revision);
    }
    cache.count
}

/// Draws the **Tileset editor** section of the 2D tab (collapsed by default, with the nested
/// **Tileset from image** cutter) and applies its edits.
pub fn section_ui(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::trace_span!("mode2d.tileset_editor").entered();
    let has_doc = world.get_resource::<Mode2d>().is_some_and(|m| m.doc.is_some());
    if !has_doc {
        return;
    }
    let mut state = world.remove_resource::<TilesetEditor>().unwrap_or_default();
    let mut scene_count = world.remove_resource::<SceneTileCount>().unwrap_or_default();
    let mut maint_state = world
        .remove_resource::<super::tileset_maintenance::MaintenanceState>()
        .unwrap_or_default();
    let mut actions = Vec::new();
    let mut maint_actions = Vec::new();
    {
        let world_ref: &World = world;
        if let Some(doc) = world_ref.get_resource::<Mode2d>().and_then(|m| m.doc.as_ref()) {
            let tilesets = doc.map.tilesets.as_slice();
            if state.tileset >= tilesets.len() {
                state.tileset = 0;
                state.select(None);
            }
            if state
                .tile
                .is_some_and(|t| tilesets.get(state.tileset).is_none_or(|s| t >= s.tile_count))
            {
                state.select(None);
            }
            let root = project_root(world_ref);
            egui::CollapsingHeader::new(tr!("ed-mode2d-tileset-editor-title", "Tileset editor"))
                .id_salt("mode2d-tileset-editor")
                .show(ui, |ui| {
                    let tokens = theme::ui_tokens(ui.ctx());
                    if let Some(set) = tilesets.get(state.tileset) {
                        tileset_row(ui, tilesets, &state, &mut actions);
                        let texture = world_ref
                            .get_resource::<TileTextures>()
                            .and_then(|t| t.get(state.tileset));
                        let view = View {
                            set,
                            texture,
                            tokens: &tokens,
                        };
                        atlas(ui, view, &state, &mut actions);
                        if let Some(tile) = state.tile {
                            ui.separator();
                            inspector(ui, view, &root, tile, &mut state, &mut actions);
                        } else {
                            ui.weak(tr!(
                                "ed-mode2d-tileset-editor-select-hint",
                                "Select a tile in the atlas (click, or focus it and press Enter) to edit its data."
                            ));
                        }
                        egui::CollapsingHeader::new(tr!(
                            "ed-mode2d-tileset-editor-scene-tiles",
                            "Scene / prefab tiles"
                        ))
                        .id_salt("mode2d-tileset-scene-tiles")
                        .show(ui, |ui| {
                            let painted_scene_count = cached_scene_count(
                                &mut scene_count,
                                SceneCountRevision {
                                    path: doc.path.clone(),
                                    images: world_ref
                                        .get_resource::<Mode2d>()
                                        .map_or(0, |mode| mode.image_generation),
                                    history: world_ref
                                        .get_resource::<UndoStack>()
                                        .map_or(0, UndoStack::revision),
                                },
                                || doc.map.scene_tiles().len(),
                            );
                            scene_tiles_section(ui, set, state.tileset, painted_scene_count, &mut actions);
                        });
                    } else {
                        ui.weak(tr!(
                            "ed-mode2d-tileset-editor-no-tilesets",
                            "The map has no tileset yet."
                        ));
                    }
                    egui::CollapsingHeader::new(tr!("ed-mode2d-tileset-editor-from-image", "Tileset from image"))
                        .id_salt("mode2d-tileset-from-image")
                        .show(ui, |ui| {
                            cutter(ui, &root, tilesets, &mut state, &tokens, &mut actions);
                        });
                    let maint_sets: Vec<(String, u32, u32, u32)> = tilesets
                        .iter()
                        .map(|s| (s.name.clone(), s.tile_count, s.tile_width, s.tile_height))
                        .collect();
                    super::tileset_maintenance::draw_section(
                        ui,
                        &maint_sets,
                        &mut maint_state,
                        &mut maint_actions,
                    );
                    if let Some(error) = &state.error {
                        let kib_status_color_1 = theme::tone(ui.ctx(), Tone::Error, ui.visuals().error_fg_color);
                        ui.colored_label(kib_status_color_1, crate::controls::status_line(crate::theme::Tone::Error, error,));
                    } else if let Some(status) = &state.status {
                        ui.weak(status);
                    }
                });
        }
    }
    run(ui.ctx(), world, &mut state, actions);
    super::tileset_maintenance::apply_actions(ui.ctx(), world, &mut maint_state, maint_actions);
    world.insert_resource(maint_state);
    world.insert_resource(scene_count);
    world.insert_resource(state);
}

fn tileset_row(
    ui: &mut egui::Ui,
    tilesets: &[TilesetDef],
    state: &TilesetEditor,
    actions: &mut Vec<EditorAction>,
) {
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-mode2d-tileset-editor-tileset", "Tileset"));
        let mut pick = state.tileset;
        let shown = tilesets.get(pick).map(|s| s.name.clone()).unwrap_or_default();
        egui::ComboBox::from_id_salt("mode2d-tileset-editor-set")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                for (i, set) in tilesets.iter().enumerate() {
                    ui.selectable_value(&mut pick, i, &set.name);
                }
            })
            .response
            .labelled_by(label.id);
        if pick != state.tileset {
            actions.push(EditorAction::Tileset(pick));
        }
        if let Some(set) = tilesets.get(state.tileset) {
            ui.weak(tr!(
                "ed-mode2d-tileset-editor-tileset-info",
                "{ $columns } columns, { $count } tiles, { $w }x{ $h } px, margin { $margin }, spacing { $spacing }",
                columns = set.columns,
                count = set.tile_count,
                w = set.tile_width,
                h = set.tile_height,
                margin = set.margin,
                spacing = set.spacing
            ));
        }
    });
}

/// The tileset being edited, its atlas texture and the theme.
#[derive(Clone, Copy)]
struct View<'a> {
    set: &'a TilesetDef,
    texture: Option<&'a egui::TextureHandle>,
    tokens: &'a ThemeTokens,
}

/// The atlas: the tileset's cells in its own grid, virtualized in both directions.
fn atlas(ui: &mut egui::Ui, view: View<'_>, state: &TilesetEditor, actions: &mut Vec<EditorAction>) {
    let set = view.set;
    let _span = tracing::trace_span!("mode2d.tileset_atlas").entered();
    let columns = set.columns.max(1);
    let rows = set.tile_count.div_ceil(columns);
    let stride = ATLAS_CELL + ATLAS_GAP;
    let total = egui::vec2(columns as f32 * stride, rows as f32 * stride);
    egui::ScrollArea::both()
        .id_salt(("mode2d-tileset-editor-atlas", state.tileset))
        .max_height(ATLAS_MAX_HEIGHT)
        .auto_shrink([false, true])
        .show_viewport(ui, |ui, viewport| {
            ui.set_min_size(total);
            let origin = ui.min_rect().min;
            if let Some(focus) = state.focus.filter(|&f| f < set.tile_count) {
                let (c, r) = (focus % columns, focus / columns);
                let rect = egui::Rect::from_min_size(
                    origin + egui::vec2(c as f32 * stride, r as f32 * stride),
                    egui::vec2(ATLAS_CELL, ATLAS_CELL),
                );
                if !ui.clip_rect().contains_rect(rect) {
                    ui.scroll_to_rect(rect, None);
                }
            }
            let first = |v: f32| ((v / stride).floor().max(0.0)) as u32;
            let last = |v: f32, n: u32| (((v / stride).ceil().max(0.0)) as u32).min(n);
            let (c0, c1) = (first(viewport.min.x), last(viewport.max.x, columns));
            let (r0, r1) = (first(viewport.min.y), last(viewport.max.y, rows));
            for r in r0..r1 {
                for c in c0..c1 {
                    let local = r * columns + c;
                    if local >= set.tile_count {
                        break;
                    }
                    let rect = egui::Rect::from_min_size(
                        origin + egui::vec2(c as f32 * stride, r as f32 * stride),
                        egui::vec2(ATLAS_CELL, ATLAS_CELL),
                    );
                    atlas_cell(ui, view, local, rect, columns, state, actions);
                }
            }
        });
}

fn atlas_cell(
    ui: &mut egui::Ui,
    view: View<'_>,
    local: u32,
    rect: egui::Rect,
    columns: u32,
    state: &TilesetEditor,
    actions: &mut Vec<EditorAction>,
) {
    let View { set, texture, tokens } = view;
    let id = ui.id().with(("tileset-atlas-cell", state.tileset, local));
    let response = ui.interact(rect, id, egui::Sense::click());
    let selected = state.tile == Some(local);
    let tile_data = set.tile(local);
    let has_data = tile_data.is_some();
    let scene_path = tile_data.and_then(|d| d.scene.as_deref());
    let name = if scene_path.is_some() {
        tr!(
            "ed-mode2d-tileset-editor-cell-scene",
            "Atlas tile { $local } (scene)",
            local = local
        )
    } else if has_data {
        tr!(
            "ed-mode2d-tileset-editor-cell-data",
            "Atlas tile { $local } (has data)",
            local = local
        )
    } else {
        tr!(
            "ed-mode2d-tileset-editor-cell",
            "Atlas tile { $local }",
            local = local
        )
    };
    response.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, selected, &name));
    if state.focus == Some(local) {
        if response.has_focus() {
            actions.push(EditorAction::Focused);
        } else {
            response.request_focus();
        }
    }
    let painter = ui.painter();
    match (texture, tiles::corner_uvs(set, local, 0)) {
        (Some(texture), Some(uv)) => {
            let uv = egui::Rect::from_min_max(egui::pos2(uv[0][0], uv[0][1]), egui::pos2(uv[2][0], uv[2][1]));
            painter.rect_filled(rect, 0.0, tokens.well);
            painter.image(texture.id(), rect, uv, egui::Color32::WHITE);
        }
        _ => {
            painter.rect_filled(rect, 0.0, tokens.well);
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                local.to_string(),
                egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
                tokens.muted,
            );
        }
    }
    painter.rect_stroke(
        rect,
        0.0,
        (1.0, tokens.overlay.grid_minor),
        egui::StrokeKind::Inside,
    );
    if has_data {
        let r = ATLAS_CELL * 0.12;
        painter.circle_filled(
            rect.right_top() + egui::vec2(-r - 1.0, r + 1.0),
            r,
            tokens.accents.active,
        );
    }
    if scene_path.is_some() {
        let r = ATLAS_CELL * 0.14;
        let c = rect.right_bottom() + egui::vec2(-r - 2.0, -r - 2.0);
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(c.x, c.y - r),
                egui::pos2(c.x + r, c.y),
                egui::pos2(c.x, c.y + r),
                egui::pos2(c.x - r, c.y),
            ],
            tokens.accents.unsaved,
            egui::Stroke::NONE,
        ));
    }
    if selected {
        painter.rect_stroke(
            rect,
            0.0,
            (2.0, tokens.overlay.selection_outline),
            egui::StrokeKind::Inside,
        );
    }
    if response.has_focus() {
        painter.rect_stroke(
            rect,
            0.0,
            (theme::FOCUS_RING_WIDTH, theme::focus_ring_color(tokens)),
            egui::StrokeKind::Outside,
        );
        let mut target = None;
        let mut stepped = false;
        let mut pick = false;
        ui.input_mut(|input| {
            for key in [
                egui::Key::ArrowLeft,
                egui::Key::ArrowRight,
                egui::Key::ArrowUp,
                egui::Key::ArrowDown,
                egui::Key::Home,
                egui::Key::End,
            ] {
                if input.consume_key(egui::Modifiers::NONE, key) {
                    stepped = true;
                    target = atlas_step(local, columns, set.tile_count, key).or(target);
                }
            }
            pick = input.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                || input.consume_key(egui::Modifiers::NONE, egui::Key::Space);
        });
        // egui turns an arrow key into a spatial focus move before the widgets run; the atlas owns
        // its arrows (the selection follows them, and an arrow at an edge keeps the focus here).
        if stepped {
            ui.memory_mut(|m| m.move_focus(egui::FocusDirection::None));
        }
        if let Some(target) = target {
            actions.push(EditorAction::Select(target));
        } else if pick {
            actions.push(EditorAction::Select(local));
        }
    }
    if response.clicked() {
        actions.push(EditorAction::Select(local));
    }
    if let Some(scene) = scene_path {
        response.on_hover_text(tr!(
            "ed-mode2d-tileset-editor-cell-hover-scene",
            "{ $name } tile { $local }, gid { $gid } — scene { $scene }",
            name = set.name,
            local = local,
            gid = set.first_gid.saturating_add(local),
            scene = scene
        ));
    } else {
        response.on_hover_text(tr!(
            "ed-mode2d-tileset-editor-cell-hover",
            "{ $name } tile { $local }, gid { $gid }",
            name = set.name,
            local = local,
            gid = set.first_gid.saturating_add(local)
        ));
    }
}

/// A labelled number field; returns its response.
fn number<N: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut N,
    range: std::ops::RangeInclusive<N>,
    speed: f64,
) -> egui::Response {
    let label = ui.label(label);
    ui.add(egui::DragValue::new(value).range(range).speed(speed))
        .labelled_by(label.id)
}

/// The id of the class field of `tile` (a text field keyed by tile, so a half-typed class never
/// moves to another tile).
fn class_field_id(tileset: usize, tile: u32) -> egui::Id {
    egui::Id::new(("mode2d-tileset-class", tileset, tile))
}

fn scene_field_id(tileset: usize, tile: u32) -> egui::Id {
    egui::Id::new(("mode2d-tileset-scene", tileset, tile))
}

/// A one-line text field that keeps its own buffer while focused and commits when focus leaves
/// (Enter, Tab, or a click elsewhere) with a change. `current` shows while it is not focused.
fn committed_text(
    ui: &mut egui::Ui,
    id: egui::Id,
    current: &str,
    label: egui::Id,
    width: f32,
) -> Option<String> {
    let focused = ui.memory(|m| m.has_focus(id));
    let mut text = if focused {
        ui.data(|d| d.get_temp::<String>(id.with("buffer")))
            .unwrap_or_else(|| current.to_string())
    } else {
        current.to_string()
    };
    let response = ui
        .add(
            crate::controls::floor_singleline(ui, &mut text)
                .id(id)
                .desired_width(width),
        )
        .labelled_by(label);
    if response.has_focus() {
        ui.data_mut(|d| d.insert_temp(id.with("buffer"), text.clone()));
    }
    if response.lost_focus() {
        // Focus loss is reported on the frame after a click or Tab, when `text` has been
        // reloaded from `current`. The temp buffer still holds the typed value.
        let committed = if focused {
            text
        } else {
            ui.data(|d| d.get_temp::<String>(id.with("buffer")))
                .unwrap_or_else(|| current.to_string())
        };
        ui.data_mut(|d| d.remove::<String>(id.with("buffer")));
        return (committed != current).then_some(committed);
    }
    None
}

fn inspector(
    ui: &mut egui::Ui,
    view: View<'_>,
    root: &Path,
    tile: u32,
    state: &mut TilesetEditor,
    actions: &mut Vec<EditorAction>,
) {
    let set = view.set;
    let tileset = state.tileset;
    let def = tile_def(set, tile);
    let edit = |op: TileOp, coalesce: bool| EditorAction::Edit {
        tileset,
        tile,
        op,
        coalesce,
    };
    ui.horizontal(|ui| {
        ui.strong(tr!(
            "ed-mode2d-tileset-editor-tile-heading",
            "Tile { $local } (gid { $gid })",
            local = tile,
            gid = set.first_gid.saturating_add(tile)
        ));
        if ui
            .button(tr!("ed-mode2d-tileset-editor-clear-tile", "Clear tile"))
            .on_hover_text(tr!(
                "ed-mode2d-tileset-editor-clear-tile-hint",
                "Remove every field of this tile (one undo step)"
            ))
            .clicked()
        {
            actions.push(edit(TileOp::Clear, false));
        }
    });
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-mode2d-tileset-editor-class", "Class"));
        if let Some(class) = committed_text(ui, class_field_id(tileset, tile), &def.class, label.id, 160.0) {
            actions.push(edit(TileOp::Class(class), false));
        }
    });
    ui.horizontal(|ui| {
        ui.label(tr!("ed-mode2d-tileset-editor-collision", "Collision"));
        for (kind, label) in [
            (
                TileCollision::Empty,
                tr!("ed-mode2d-tileset-editor-collision-empty", "Empty"),
            ),
            (
                TileCollision::Solid,
                tr!("ed-mode2d-tileset-editor-collision-solid", "Solid"),
            ),
            (
                TileCollision::OneWay,
                tr!("ed-mode2d-tileset-editor-collision-one-way", "One way"),
            ),
        ] {
            if ui.radio(def.collision == kind, label).clicked() && def.collision != kind {
                actions.push(edit(TileOp::Collision(kind), false));
            }
        }
    });
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-mode2d-tileset-editor-scene", "Scene / prefab"));
        let current_scene = def.scene.as_deref().unwrap_or("");
        if let Some(next_scene) =
            committed_text(ui, scene_field_id(tileset, tile), current_scene, label.id, 160.0)
        {
            let value = (!next_scene.trim().is_empty()).then_some(next_scene);
            actions.push(edit(TileOp::Scene(value), false));
        }
        if ui
            .add(crate::controls::floor_button(
                ui,
                tr!("ed-mode2d-tileset-editor-scene-browse", "Browse…"),
            ))
            .on_hover_text(tr!(
                "ed-mode2d-tileset-editor-scene-browse-hint",
                "Pick a prefab or scene file placed at each painted cell"
            ))
            .clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .set_title(tr!(
                    "ed-mode2d-tileset-editor-scene-browse-title",
                    "Scene or prefab tile"
                ))
                .add_filter("Prefab / Scene", &["ron"])
                .set_directory(root)
                .pick_file()
        {
            actions.push(EditorAction::SceneFile { tileset, tile, path });
        }
        if ui
            .add_enabled(
                def.scene.is_some(),
                egui::Button::new(tr!("ed-mode2d-tileset-editor-scene-clear", "Clear")).small(),
            )
            .clicked()
        {
            actions.push(edit(TileOp::Scene(None), false));
        }
    });
    egui::CollapsingHeader::new(tr!("ed-mode2d-tileset-editor-shapes", "Shapes"))
        .id_salt("mode2d-tileset-shapes")
        .default_open(true)
        .show(ui, |ui| shapes(ui, view, &def, state, actions));
    egui::CollapsingHeader::new(tr!("ed-mode2d-tileset-editor-properties", "Custom properties"))
        .id_salt("mode2d-tileset-properties")
        .show(ui, |ui| properties(ui, tileset, tile, &def, state, actions));
    egui::CollapsingHeader::new(tr!("ed-mode2d-tileset-editor-animation", "Animation"))
        .id_salt("mode2d-tileset-animation")
        .show(ui, |ui| animation(ui, set, tileset, tile, &def, state, actions));
    egui::CollapsingHeader::new(tr!("ed-mode2d-tileset-editor-alternatives", "Alternatives"))
        .id_salt("mode2d-tileset-alternatives")
        .show(ui, |ui| alternatives(ui, tileset, tile, &def, actions));
}

/// Lists every tile of `set` that assigns a prefab/scene (`TileDef::scene`), with Select, Paint
/// and Clear controls and the count of painted scene tiles in the map.
fn scene_tiles_section(
    ui: &mut egui::Ui,
    set: &TilesetDef,
    tileset: usize,
    painted_count: usize,
    actions: &mut Vec<EditorAction>,
) {
    let entries: Vec<(u32, &str)> = set
        .tiles
        .iter()
        .filter_map(|def| def.scene.as_deref().map(|scene| (def.id, scene)))
        .collect();
    ui.weak(tr!(
        "ed-mode2d-tileset-editor-scene-tiles-summary",
        "{ $defined } scene tiles in tileset, { $painted } painted in map",
        defined = entries.len(),
        painted = painted_count
    ));
    if entries.is_empty() {
        ui.weak(tr!(
            "ed-mode2d-tileset-editor-scene-tiles-empty",
            "Select a tile above and assign a Scene / prefab path to create a scene tile."
        ));
        return;
    }
    let row_height = ui.spacing().interact_size.y + 4.0;
    egui::ScrollArea::vertical()
        .id_salt(("mode2d-tileset-scene-tiles-list", tileset))
        .max_height(160.0)
        .show_rows(ui, row_height, entries.len(), |ui, range| {
            for &(local, scene) in &entries[range] {
                let gid = set.first_gid.saturating_add(local);
                ui.horizontal(|ui| {
                    ui.label(tr!(
                        "ed-mode2d-tileset-editor-scene-tile-row",
                        "Tile { $local }: { $scene }",
                        local = local,
                        scene = scene
                    ));
                    if ui
                        .add(crate::controls::floor_button(
                            ui,
                            tr!("ed-mode2d-tileset-editor-scene-select", "Select"),
                        ))
                        .on_hover_text(tr!(
                            "ed-mode2d-tileset-editor-scene-select-hint",
                            "Inspect tile { $local } in the tileset editor",
                            local = local
                        ))
                        .clicked()
                    {
                        actions.push(EditorAction::Select(local));
                    }
                    if ui
                        .add(crate::controls::floor_button(
                            ui,
                            tr!("ed-mode2d-tileset-editor-scene-paint", "Paint"),
                        ))
                        .on_hover_text(tr!(
                            "ed-mode2d-tileset-editor-scene-paint-hint",
                            "Pick tile { $local } (gid { $gid }) as the active brush",
                            local = local,
                            gid = gid
                        ))
                        .clicked()
                    {
                        actions.push(EditorAction::PaintTile(gid));
                    }
                    if ui
                        .add(crate::controls::floor_button(
                            ui,
                            tr!("ed-mode2d-tileset-editor-scene-remove", "Remove"),
                        ))
                        .on_hover_text(tr!(
                            "ed-mode2d-tileset-editor-scene-remove-hint",
                            "Clear the scene path from tile { $local } (one undo step)",
                            local = local
                        ))
                        .clicked()
                    {
                        actions.push(EditorAction::Edit {
                            tileset,
                            tile: local,
                            op: TileOp::Scene(None),
                            coalesce: false,
                        });
                    }
                });
            }
        });
}

/// The shape kind picker, the polygon list, the canvas and the point rows.
fn shapes(
    ui: &mut egui::Ui,
    view: View<'_>,
    def: &TileDef,
    state: &TilesetEditor,
    actions: &mut Vec<EditorAction>,
) {
    let set = view.set;
    let (tileset, tile, kind) = (state.tileset, def.id, state.shape);
    let edit = |polygons: Vec<TilePolygon>, coalesce: bool| EditorAction::Edit {
        tileset,
        tile,
        op: TileOp::Shapes(kind, polygons),
        coalesce,
    };
    ui.horizontal(|ui| {
        for (k, label) in [
            (
                TileShapeKind::Collision,
                tr!("ed-mode2d-tileset-editor-shape-collision", "Collision"),
            ),
            (
                TileShapeKind::Navigation,
                tr!("ed-mode2d-tileset-editor-shape-navigation", "Navigation"),
            ),
            (
                TileShapeKind::Occlusion,
                tr!("ed-mode2d-tileset-editor-shape-occlusion", "Occlusion"),
            ),
        ] {
            if ui.selectable_label(state.shape == k, label).clicked() && state.shape != k {
                actions.push(EditorAction::Shape(k));
            }
        }
    });
    let polygons = match tile_polygons(def, kind) {
        Ok(p) => p,
        Err(e) => {
            let kib_status_color_2 = theme::tone(ui.ctx(), Tone::Error, ui.visuals().error_fg_color);
            ui.colored_label(
                kib_status_color_2,
                crate::controls::status_line(crate::theme::Tone::Error, e.to_string()),
            );
            return;
        }
    };
    let current = state.polygon.min(polygons.len().saturating_sub(1));
    ui.horizontal_wrapped(|ui| {
        for i in 0..polygons.len() {
            let label = tr!("ed-mode2d-tileset-editor-polygon-n", "Polygon { $n }", n = i + 1);
            if ui.selectable_label(i == current, label).clicked() && i != state.polygon {
                actions.push(EditorAction::Polygon(i));
            }
        }
        if ui
            .button(tr!("ed-mode2d-tileset-editor-add-polygon", "Add polygon"))
            .on_hover_text(tr!(
                "ed-mode2d-tileset-editor-add-polygon-hint",
                "Add a polygon covering the whole tile; drag its points to shape it"
            ))
            .clicked()
        {
            let mut next = polygons.clone();
            next.push(full_tile_polygon(set));
            actions.push(edit(next, false));
            actions.push(EditorAction::Polygon(polygons.len()));
        }
        if !polygons.is_empty() {
            if ui
                .button(tr!("ed-mode2d-tileset-editor-remove-polygon", "Remove polygon"))
                .clicked()
            {
                let mut next = polygons.clone();
                next.remove(current);
                actions.push(edit(next, false));
                actions.push(EditorAction::Polygon(current.saturating_sub(1)));
            }
            if ui
                .button(tr!("ed-mode2d-tileset-editor-clear-shapes", "Clear shapes"))
                .clicked()
            {
                actions.push(edit(Vec::new(), false));
                actions.push(EditorAction::Polygon(0));
            }
        }
    });
    canvas(ui, view, &polygons, current, state, actions);
    let Some(polygon) = polygons.get(current) else {
        ui.weak(tr!(
            "ed-mode2d-tileset-editor-no-polygons",
            "No polygons of this kind. Add polygon starts one covering the tile."
        ));
        return;
    };
    ui.weak(tr!(
        "ed-mode2d-tileset-editor-canvas-hint",
        "Drag a point to move it, click an edge to add a point there, right-click a point to remove it."
    ));
    let max = [set.tile_width as f32, set.tile_height as f32];
    for (j, point) in polygon.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(tr!("ed-mode2d-tileset-editor-point-n", "Point { $n }", n = j + 1));
            let mut p = *point;
            let rx = number(
                ui,
                &tr!("ed-mode2d-tileset-editor-x", "x"),
                &mut p[0],
                -max[0]..=max[0] * 2.0,
                0.25,
            );
            let ry = number(
                ui,
                &tr!("ed-mode2d-tileset-editor-y", "y"),
                &mut p[1],
                -max[1]..=max[1] * 2.0,
                0.25,
            );
            if p != *point {
                let mut next = polygons.clone();
                next[current][j] = p;
                actions.push(edit(next, true));
            }
            if rx.drag_stopped() || rx.lost_focus() || ry.drag_stopped() || ry.lost_focus() {
                actions.push(EditorAction::Seal);
            }
            if ui
                .add_enabled(
                    polygon.len() > 3,
                    egui::Button::new(tr!("ed-mode2d-tileset-editor-remove-point", "Remove")).small(),
                )
                .clicked()
            {
                let mut next = polygons.clone();
                next[current].remove(j);
                actions.push(edit(next, false));
            }
            if ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-mode2d-tileset-editor-insert-point", "Insert after"),
                ))
                .clicked()
            {
                let mut next = polygons.clone();
                next[current] = split_edge(polygon, j);
                actions.push(edit(next, false));
            }
        });
    }
}

/// The enlarged tile with the polygons of the shown kind; the current one has draggable points.
fn canvas(
    ui: &mut egui::Ui,
    view: View<'_>,
    polygons: &[TilePolygon],
    current: usize,
    state: &TilesetEditor,
    actions: &mut Vec<EditorAction>,
) {
    let View { set, texture, tokens } = view;
    let _span = tracing::trace_span!("mode2d.tileset_shape_canvas").entered();
    let (tw, th) = (set.tile_width.max(1) as f32, set.tile_height.max(1) as f32);
    let scale = (CANVAS_SIDE / tw).min(CANVAS_SIDE / th);
    let size = egui::vec2(tw * scale, th * scale);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click_and_drag());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Other,
            true,
            tr!(
                "ed-mode2d-tileset-editor-canvas",
                "Shape canvas: tile { $local }, { $count } polygons",
                local = state.tile.unwrap_or(0),
                count = polygons.len()
            ),
        )
    });
    let to_screen = |p: [f32; 2]| rect.min + egui::vec2(p[0] * scale, p[1] * scale);
    let to_tile = |p: egui::Pos2| [(p.x - rect.min.x) / scale, (p.y - rect.min.y) / scale];
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, tokens.well);
    if let (Some(texture), Some(uv)) = (texture, state.tile.and_then(|t| tiles::corner_uvs(set, t, 0))) {
        let uv = egui::Rect::from_min_max(egui::pos2(uv[0][0], uv[0][1]), egui::pos2(uv[2][0], uv[2][1]));
        painter.image(texture.id(), rect, uv, egui::Color32::WHITE);
    }
    painter.rect_stroke(rect, 0.0, (1.0, tokens.overlay.bounds), egui::StrokeKind::Inside);
    for (i, polygon) in polygons.iter().enumerate() {
        let points: Vec<egui::Pos2> = polygon.iter().map(|&p| to_screen(p)).collect();
        let color = if i == current {
            tokens.overlay.selection_outline
        } else {
            tokens.overlay.grid_major
        };
        painter.add(egui::Shape::closed_line(points.clone(), (1.5, color)));
        if i == current {
            for (j, p) in points.iter().enumerate() {
                let held = state.drag == Some(j);
                painter.circle_filled(
                    *p,
                    HANDLE_RADIUS,
                    if held { tokens.accents.active } else { color },
                );
            }
        }
    }
    let Some(polygon) = polygons.get(current) else {
        return;
    };
    let edit = |next: TilePolygon, coalesce: bool| {
        let mut all = polygons.to_vec();
        all[current] = next;
        EditorAction::Edit {
            tileset: state.tileset,
            tile: state.tile.unwrap_or(0),
            op: TileOp::Shapes(state.shape, all),
            coalesce,
        }
    };
    let near = |pos: egui::Pos2| {
        polygon
            .iter()
            .enumerate()
            .map(|(j, &p)| (j, to_screen(p).distance(pos)))
            .filter(|(_, d)| *d <= GRAB_RADIUS)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(j, _)| j)
    };
    // The grab test uses where the press began: by the time a drag is recognized the pointer has
    // already moved past the drag threshold.
    if response.drag_started()
        && let Some(pos) = ui.input(|i| i.pointer.press_origin())
        && let Some(j) = near(pos)
    {
        actions.push(EditorAction::Drag(Some(j)));
    }
    if response.dragged()
        && let (Some(j), Some(pos)) = (state.drag, response.interact_pointer_pos())
        && j < polygon.len()
    {
        let p = snap_point(set, to_tile(pos));
        if polygon[j] != p {
            let mut next = polygon.clone();
            next[j] = p;
            actions.push(edit(next, true));
        }
    }
    if response.drag_stopped() && state.drag.is_some() {
        actions.push(EditorAction::Drag(None));
    }
    if response.clicked()
        && let Some(pos) = response.interact_pointer_pos()
        && near(pos).is_none()
    {
        let tile_pos = to_tile(pos);
        if let Some(after) = nearest_edge(polygon, tile_pos)
            && segment_distance(polygon[after], polygon[(after + 1) % polygon.len()], tile_pos) * scale
                <= GRAB_RADIUS
        {
            let mut next = polygon.clone();
            next.insert(after + 1, snap_point(set, tile_pos));
            actions.push(edit(next, false));
        }
    }
    if response.secondary_clicked()
        && let Some(pos) = response.interact_pointer_pos()
        && let Some(j) = near(pos)
        && polygon.len() > 3
    {
        let mut next = polygon.clone();
        next.remove(j);
        actions.push(edit(next, false));
    }
}

fn properties(
    ui: &mut egui::Ui,
    tileset: usize,
    tile: u32,
    def: &TileDef,
    state: &mut TilesetEditor,
    actions: &mut Vec<EditorAction>,
) {
    let edit = |op: TileOp, coalesce: bool| EditorAction::Edit {
        tileset,
        tile,
        op,
        coalesce,
    };
    let mut any = false;
    for (key, value) in def.properties.iter().filter(|(k, _)| !is_reserved_key(k)) {
        any = true;
        ui.horizontal(|ui| {
            let label = ui.label(key);
            ui.weak(PropertyKind::of(value).name());
            let set = |v: PropertyValue, coalesce: bool| edit(TileOp::Property(key.clone(), v), coalesce);
            let id = egui::Id::new(("mode2d-tileset-property", tileset, tile, key.as_str()));
            let seal = |r: &egui::Response| r.drag_stopped() || r.lost_focus();
            match value {
                PropertyValue::Bool(b) => {
                    let mut v = *b;
                    if ui.checkbox(&mut v, "").labelled_by(label.id).changed() {
                        actions.push(set(PropertyValue::Bool(v), false));
                    }
                }
                PropertyValue::Int(i) => {
                    let mut v = *i;
                    let r = ui.add(egui::DragValue::new(&mut v)).labelled_by(label.id);
                    if v != *i {
                        actions.push(set(PropertyValue::Int(v), true));
                    }
                    if seal(&r) {
                        actions.push(EditorAction::Seal);
                    }
                }
                PropertyValue::Float(f) => {
                    let mut v = *f;
                    let r = ui
                        .add(egui::DragValue::new(&mut v).speed(0.05))
                        .labelled_by(label.id);
                    if v != *f && v.is_finite() {
                        actions.push(set(PropertyValue::Float(v), true));
                    }
                    if seal(&r) {
                        actions.push(EditorAction::Seal);
                    }
                }
                PropertyValue::Object(o) => {
                    let mut v = *o;
                    let r = ui.add(egui::DragValue::new(&mut v)).labelled_by(label.id);
                    if v != *o {
                        actions.push(set(PropertyValue::Object(v), true));
                    }
                    if seal(&r) {
                        actions.push(EditorAction::Seal);
                    }
                }
                PropertyValue::String(s) => {
                    if let Some(t) = committed_text(ui, id, s, label.id, 160.0) {
                        actions.push(set(PropertyValue::String(t), false));
                    }
                }
                PropertyValue::Color(s) => {
                    if let Some(t) = committed_text(ui, id, s, label.id, 100.0) {
                        actions.push(set(PropertyValue::Color(t), false));
                    }
                }
                PropertyValue::File(s) => {
                    if let Some(t) = committed_text(ui, id, s, label.id, 160.0) {
                        actions.push(set(PropertyValue::File(t), false));
                    }
                }
            }
            if ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-mode2d-tileset-editor-remove-property", "Remove"),
                ))
                .on_hover_text(tr!(
                    "ed-mode2d-tileset-editor-remove-property-hint",
                    "Remove this property"
                ))
                .clicked()
            {
                actions.push(edit(TileOp::RemoveProperty(key.clone()), false));
            }
        });
    }
    if !any {
        ui.weak(tr!(
            "ed-mode2d-tileset-editor-no-properties",
            "No custom properties."
        ));
    }
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-mode2d-tileset-editor-new-key", "Key"));
        ui.add(crate::controls::floor_singleline(ui, &mut state.new_key).desired_width(120.0))
            .labelled_by(label.id);
        let kind_label = ui.label(tr!("ed-mode2d-tileset-editor-new-type", "Type"));
        egui::ComboBox::from_id_salt("mode2d-tileset-new-kind")
            .selected_text(state.new_kind.name())
            .show_ui(ui, |ui| {
                for kind in PropertyKind::ALL {
                    ui.selectable_value(&mut state.new_kind, kind, kind.name());
                }
            })
            .response
            .labelled_by(kind_label.id);
        if ui
            .button(tr!("ed-mode2d-tileset-editor-add-property", "Add property"))
            .clicked()
        {
            let key = state.new_key.trim().to_string();
            actions.push(edit(TileOp::Property(key, state.new_kind.initial()), false));
        }
    });
}

fn animation(
    ui: &mut egui::Ui,
    set: &TilesetDef,
    tileset: usize,
    tile: u32,
    def: &TileDef,
    state: &mut TilesetEditor,
    actions: &mut Vec<EditorAction>,
) {
    let edit = |op: TileOp, coalesce: bool| EditorAction::Edit {
        tileset,
        tile,
        op,
        coalesce,
    };
    let frames = &def.animation;
    if frames.is_empty() {
        ui.weak(tr!(
            "ed-mode2d-tileset-editor-static",
            "A static tile (no frames)."
        ));
    } else {
        let total: u64 = frames.iter().map(|f| u64::from(f.duration_ms)).sum();
        ui.weak(tr!(
            "ed-mode2d-tileset-editor-frames-total",
            "{ $count } frames, { $ms } ms per loop",
            count = frames.len(),
            ms = total
        ));
    }
    let last_tile = set.tile_count.saturating_sub(1);
    for (i, frame) in frames.iter().enumerate() {
        ui.horizontal(|ui| {
            ui.label(tr!("ed-mode2d-tileset-editor-frame-n", "Frame { $n }", n = i + 1));
            let mut f = *frame;
            let rt = number(
                ui,
                &tr!("ed-mode2d-tileset-editor-frame-tile", "tile"),
                &mut f.tile,
                0..=last_tile,
                0.1,
            );
            let rd = number(
                ui,
                &tr!("ed-mode2d-tileset-editor-frame-ms", "ms"),
                &mut f.duration_ms,
                1..=60_000,
                1.0,
            );
            if f != *frame {
                let mut next = frames.clone();
                next[i] = f;
                actions.push(edit(TileOp::Animation(next), true));
            }
            if rt.drag_stopped() || rt.lost_focus() || rd.drag_stopped() || rd.lost_focus() {
                actions.push(EditorAction::Seal);
            }
            if ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-mode2d-tileset-editor-remove-frame", "Remove"),
                ))
                .clicked()
            {
                let mut next = frames.clone();
                next.remove(i);
                actions.push(edit(TileOp::Animation(next), false));
            }
        });
    }
    ui.horizontal(|ui| {
        if ui
            .button(tr!("ed-mode2d-tileset-editor-add-frame", "Add frame"))
            .clicked()
        {
            let mut next = frames.clone();
            let frame = next.last().map_or(
                TileFrame {
                    tile,
                    duration_ms: DEFAULT_FRAME_MS,
                },
                |f| TileFrame {
                    tile: (f.tile + 1).min(last_tile),
                    duration_ms: f.duration_ms,
                },
            );
            next.push(frame);
            actions.push(edit(TileOp::Animation(next), false));
        }
        if !frames.is_empty()
            && ui
                .button(tr!("ed-mode2d-tileset-editor-clear-animation", "Clear animation"))
                .clicked()
        {
            actions.push(edit(TileOp::Animation(Vec::new()), false));
        }
    });
    ui.horizontal(|ui| {
        number(ui, &tr!("ed-mode2d-tileset-editor-grid-count", "Frames"), &mut state.grid[0], 1..=256, 0.1);
        number(ui, &tr!("ed-mode2d-tileset-editor-grid-ms", "ms each"), &mut state.grid[1], 1..=60_000, 1.0);
        number(ui, &tr!("ed-mode2d-tileset-editor-grid-columns", "Columns"), &mut state.grid[2], 1..=256, 0.1);
        if ui
            .button(tr!("ed-mode2d-tileset-editor-fill-from-atlas", "Fill from atlas"))
            .on_hover_text(tr!(
                "ed-mode2d-tileset-editor-fill-from-atlas-hint",
                "Frames read from the atlas starting at this tile, Columns cells across, then down one atlas row"
            ))
            .clicked()
        {
            let [count, duration_ms, columns] = state.grid;
            actions.push(edit(
                TileOp::AnimationGrid {
                    count,
                    duration_ms,
                    columns,
                },
                false,
            ));
        }
    });
}

fn alternatives(
    ui: &mut egui::Ui,
    tileset: usize,
    tile: u32,
    def: &TileDef,
    actions: &mut Vec<EditorAction>,
) {
    let list = match tile_alternatives(def) {
        Ok(list) => list,
        Err(e) => {
            let kib_status_color_3 = theme::tone(ui.ctx(), Tone::Error, ui.visuals().error_fg_color);
            ui.colored_label(
                kib_status_color_3,
                crate::controls::status_line(crate::theme::Tone::Error, e.to_string()),
            );
            return;
        }
    };
    ui.weak(tr!(
        "ed-mode2d-tileset-editor-alternatives-hint",
        "Flipped or transposed variants of this tile the palette offers (x: mirror, y: flip, d: transpose)."
    ));
    ui.horizontal_wrapped(|ui| {
        for alt in all_alternatives() {
            let mut on = list.contains(&alt);
            let token = alt.token();
            let label = tr!(
                "ed-mode2d-tileset-editor-alternative",
                "Flip { $token }",
                token = token
            );
            if ui.checkbox(&mut on, label).changed() {
                actions.push(EditorAction::Edit {
                    tileset,
                    tile,
                    op: TileOp::Alternatives(toggle_alternative(&list, alt, on)),
                    coalesce: false,
                });
            }
        }
    });
}

/// The **Tileset from image** form, the drop target and the preview.
fn cutter(
    ui: &mut egui::Ui,
    root: &Path,
    tilesets: &[TilesetDef],
    state: &mut TilesetEditor,
    tokens: &ThemeTokens,
    actions: &mut Vec<EditorAction>,
) {
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-mode2d-tileset-editor-image", "Image"));
        ui.add(crate::controls::floor_singleline(ui, &mut state.cut.image).desired_width(200.0))
            .labelled_by(label.id);
        if ui
            .button(tr!("ed-mode2d-tileset-editor-browse", "Browse…"))
            .on_hover_text(tr!(
                "ed-mode2d-tileset-editor-browse-hint",
                "Pick a PNG image to cut into tiles"
            ))
            .clicked()
            && let Some(path) = crate::file_dialog::FileDialog::new()
                .set_title(tr!("ed-mode2d-tileset-editor-browse-title", "Tileset image"))
                .add_filter("PNG", &["png"])
                .set_directory(root)
                .pick_file()
        {
            actions.push(EditorAction::CutImage(path));
        }
    });
    // A file dropped from the operating system while the pointer is over this zone fills the path.
    let zone = ui
        .scope(|ui| {
            egui::Frame::group(ui.style())
                .fill(tokens.well)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.weak(tr!("ed-mode2d-tileset-editor-drop", "Drop an image here"));
                })
                .response
        })
        .inner;
    let dropped = ui.input(|i| {
        let over = i.pointer.latest_pos().is_some_and(|p| zone.rect.contains(p));
        over.then(|| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .find(|p| !p.as_os_str().is_empty())
        })
        .flatten()
    });
    if let Some(path) = dropped {
        actions.push(EditorAction::CutImage(path));
    }
    ui.horizontal(|ui| {
        number(
            ui,
            &tr!("ed-mode2d-tileset-editor-cell-width", "Cell width"),
            &mut state.cut.tile_size[0],
            1..=MAX_NEW_TILE_SIDE,
            0.1,
        );
        number(
            ui,
            &tr!("ed-mode2d-tileset-editor-cell-height", "height"),
            &mut state.cut.tile_size[1],
            1..=MAX_NEW_TILE_SIDE,
            0.1,
        );
    });
    ui.horizontal(|ui| {
        ui.checkbox(
            &mut state.cut.auto_grid,
            tr!("ed-mode2d-tileset-editor-auto-grid", "Guess margin and spacing"),
        );
        ui.add_enabled_ui(!state.cut.auto_grid, |ui| {
            number(
                ui,
                &tr!("ed-mode2d-tileset-editor-margin", "Margin"),
                &mut state.cut.margin,
                0..=MAX_NEW_TILE_SIDE,
                0.1,
            );
            number(
                ui,
                &tr!("ed-mode2d-tileset-editor-spacing", "Spacing"),
                &mut state.cut.spacing,
                0..=MAX_NEW_TILE_SIDE,
                0.1,
            );
        });
    });
    ui.horizontal(|ui| {
        number(
            ui,
            &tr!("ed-mode2d-tileset-editor-alpha", "Alpha threshold"),
            &mut state.cut.alpha_threshold,
            0..=254,
            1.0,
        );
        ui.checkbox(
            &mut state.cut.trim,
            tr!("ed-mode2d-tileset-editor-trim", "Drop trailing empty cells"),
        );
    });
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-mode2d-tileset-editor-name", "Name"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut state.cut.name)
                .hint_text(tr!("ed-mode2d-tileset-editor-name-hint", "image name"))
                .desired_width(140.0),
        )
        .labelled_by(label.id);
        let target = ui.label(tr!("ed-mode2d-tileset-editor-target", "Into"));
        let shown = state.cut.replace.and_then(|i| tilesets.get(i)).map_or_else(
            || tr!("ed-mode2d-tileset-editor-new-tileset", "a new tileset"),
            |s| {
                tr!(
                    "ed-mode2d-tileset-editor-replace-named",
                    "replace { $name }",
                    name = s.name
                )
            },
        );
        egui::ComboBox::from_id_salt("mode2d-tileset-cut-target")
            .selected_text(shown)
            .show_ui(ui, |ui| {
                ui.selectable_value(
                    &mut state.cut.replace,
                    None,
                    tr!("ed-mode2d-tileset-editor-new-tileset", "a new tileset"),
                );
                for (i, set) in tilesets.iter().enumerate() {
                    ui.selectable_value(
                        &mut state.cut.replace,
                        Some(i),
                        tr!(
                            "ed-mode2d-tileset-editor-replace-named",
                            "replace { $name }",
                            name = set.name
                        ),
                    );
                }
            })
            .response
            .labelled_by(target.id);
    });
    if state.cut.replace.is_some_and(|i| i >= tilesets.len()) {
        state.cut.replace = None;
    }
    let current = state.preview.as_ref().is_some_and(|p| p.form == state.cut);
    ui.horizontal(|ui| {
        if ui
            .button(tr!("ed-mode2d-tileset-editor-preview", "Preview"))
            .clicked()
        {
            actions.push(EditorAction::Preview);
        }
        let apply = if state.cut.replace.is_some() {
            tr!("ed-mode2d-tileset-editor-apply-replace", "Replace tileset")
        } else {
            tr!("ed-mode2d-tileset-editor-apply-add", "Add tileset")
        };
        if ui
            .add_enabled(current, egui::Button::new(apply))
            .on_disabled_hover_text(tr!(
                "ed-mode2d-tileset-editor-apply-disabled",
                "Preview the current settings first"
            ))
            .clicked()
        {
            actions.push(EditorAction::ApplyCut);
        }
    });
    if let Some(preview) = state.preview.as_mut() {
        if !current {
            let kib_status_color_4 = theme::tone(ui.ctx(), Tone::Warn, tokens.warn);
            ui.colored_label(
                kib_status_color_4,
                crate::controls::status_line(
                    crate::theme::Tone::Warn,
                    tr!(
                        "ed-mode2d-tileset-editor-preview-stale",
                        "The settings changed since the preview."
                    ),
                ),
            );
        }
        preview_image(ui, preview, tokens);
    }
}

/// The previewed image with the cut's grid; cells with no visible pixel are shaded.
fn preview_image(ui: &mut egui::Ui, preview: &mut CutPreview, tokens: &ThemeTokens) {
    let _span = tracing::trace_span!("mode2d.tileset_cut_preview").entered();
    if let Some(pixels) = preview.pixels.take() {
        let limit = ui.ctx().input(|i| i.max_texture_side);
        if pixels.size[0].max(pixels.size[1]) <= limit {
            preview.texture = Some(ui.ctx().load_texture(
                "mode2d-tileset-cut-preview",
                pixels,
                egui::TextureOptions::NEAREST,
            ));
        }
    }
    let set = &preview.cut.tileset;
    let (iw, ih) = (set.image_width.max(1) as f32, set.image_height.max(1) as f32);
    let scale = (PREVIEW_SIDE / iw).min(PREVIEW_SIDE / ih).min(4.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(iw * scale, ih * scale), egui::Sense::hover());
    response.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Other,
            true,
            tr!(
                "ed-mode2d-tileset-editor-preview-name",
                "Cut preview: { $count } tiles, { $empty } empty",
                count = set.tile_count,
                empty = preview.cut.empty.len()
            ),
        )
    });
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, tokens.well);
    if let Some(texture) = &preview.texture {
        painter.image(
            texture.id(),
            rect,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }
    let grid = &preview.cut.grid;
    let [columns, rows] = preview.cut.cells;
    // At most one outline per visible cell, and none when the cells are smaller than 3 points.
    if grid.tile_width as f32 * scale >= 3.0 && grid.tile_height as f32 * scale >= 3.0 {
        for local in 0..set.tile_count.min(columns.saturating_mul(rows)) {
            let [x, y, w, h] = grid.cell_rect(local % columns.max(1), local / columns.max(1));
            let cell = egui::Rect::from_min_size(
                rect.min + egui::vec2(x as f32 * scale, y as f32 * scale),
                egui::vec2(w as f32 * scale, h as f32 * scale),
            );
            if preview.cut.empty.binary_search(&local).is_ok() {
                painter.rect_filled(cell, 0.0, tokens.shade);
            }
            painter.rect_stroke(
                cell,
                0.0,
                (1.0, tokens.overlay.grid_major),
                egui::StrokeKind::Inside,
            );
        }
    }
    let file = preview
        .image_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    ui.weak(tr!(
        "ed-mode2d-tileset-editor-preview-summary",
        "{ $file }: { $columns } x { $rows } cells, { $count } tiles, { $empty } empty, margin { $margin }, spacing { $spacing }",
        file = file,
        columns = columns,
        rows = rows,
        count = set.tile_count,
        empty = preview.cut.empty.len(),
        margin = grid.margin,
        spacing = grid.spacing
    ));
}

// ---- Agent surface --------------------------------------------------------------------------

/// The section's view state as JSON.
fn view_json(world: &World, state: &TilesetEditor) -> Value {
    let set = world
        .get_resource::<Mode2d>()
        .and_then(|m| m.doc.as_ref())
        .and_then(|d| d.map.tilesets.get(state.tileset));
    json!({
        "tileset": set.map(|s| s.name.clone()),
        "tileset_index": state.tileset,
        "tile": state.tile,
        "tile_count": set.map(|s| s.tile_count),
        "shape": state.shape.name(),
        "polygon": state.polygon,
        "cut": {
            "image": state.cut.image,
            "tile_size": state.cut.tile_size,
            "auto_grid": state.cut.auto_grid,
            "preview": state.preview.as_ref().map(|p| json!({
                "current": p.form == state.cut,
                "tile_count": p.cut.tileset.tile_count,
                "cells": p.cut.cells,
                "empty": p.cut.empty,
                "margin": p.cut.grid.margin,
                "spacing": p.cut.grid.spacing,
            })),
        },
        "error": state.error,
    })
}

/// `editor.tileset_editor`.
fn tileset_editor(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // Parse and validate every supplied field before mutating the view state so any error leaves
    // the section unchanged.
    let (tileset, tile, shape, polygon, cut_image) = {
        let doc = world
            .get_resource::<Mode2d>()
            .and_then(|m| m.doc.as_ref())
            .ok_or_else(|| mode2d_error(&Mode2dError::NoMap))?;
        let tilesets = &doc.map.tilesets;
        let current_tileset = world.get_resource::<TilesetEditor>().map_or(0, |s| s.tileset);

        let tileset = if let Some(v) = params.get("tileset").filter(|v| !v.is_null()) {
            let index = match v {
                Value::String(name) => tilesets.iter().position(|s| &s.name == name),
                other => other.as_u64().and_then(|i| usize::try_from(i).ok()),
            }
            .filter(|&i| i < tilesets.len())
            .ok_or_else(|| bad(format!("the map has no tileset {v}")))?;
            Some(index)
        } else {
            None
        };

        let target_tileset = tileset.unwrap_or(current_tileset);
        let tile = if let Some(v) = params.get("tile") {
            let tile = match v {
                Value::Null => None,
                other => Some(
                    other
                        .as_u64()
                        .and_then(|t| u32::try_from(t).ok())
                        .ok_or_else(|| bad("`tile` is a local tile id or null"))?,
                ),
            };
            let count = tilesets.get(target_tileset).map_or(0, |s| s.tile_count);
            if let Some(t) = tile.filter(|&t| t >= count) {
                return Err(bad(format!("tile {t} is past the tileset's {count} tiles")));
            }
            Some(tile)
        } else {
            None
        };

        let shape = if let Some(v) = params.get("shape").filter(|v| !v.is_null()) {
            let name = v
                .as_str()
                .ok_or_else(|| bad("`shape` is collision, navigation or occlusion"))?;
            Some(
                TileShapeKind::parse(name)
                    .ok_or_else(|| bad("`shape` is collision, navigation or occlusion"))?,
            )
        } else {
            None
        };

        let polygon = if let Some(v) = params.get("polygon") {
            Some(
                v.as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                    .ok_or_else(|| bad("`polygon` is an index"))?,
            )
        } else {
            None
        };

        let cut_image = if let Some(v) = params.get("cut_image").filter(|v| !v.is_null()) {
            let image = v.as_str().ok_or_else(|| bad("`cut_image` is a path string"))?;
            resolve_path(world, "cut_image", image)?;
            Some(image.to_string())
        } else {
            None
        };

        (tileset, tile, shape, polygon, cut_image)
    };

    let mut state = world.remove_resource::<TilesetEditor>().unwrap_or_default();
    if let Some(index) = tileset
        && index != state.tileset
    {
        state.tileset = index;
        state.select(None);
    }
    if let Some(tile) = tile {
        state.select(tile);
        state.focus = tile;
    }
    if let Some(kind) = shape
        && kind != state.shape
    {
        state.shape = kind;
        state.polygon = 0;
        state.drag = None;
    }
    if let Some(index) = polygon {
        state.polygon = index;
    }
    if let Some(image) = cut_image {
        state.cut.image = image;
        state.preview = None;
    }
    let out = view_json(world, &state);
    world.insert_resource(state);
    Ok(out)
}

const VIEW_PARAMS: &[ParamSchema] = &[
    param(
        "tileset",
        "string|integer",
        false,
        "Show this tileset (name or index) in the atlas; changing it clears the selection.",
    ),
    param(
        "tile",
        "integer|null",
        false,
        "Select this local tile (its atlas cell takes the keyboard focus); null clears.",
    ),
    param(
        "shape",
        "string",
        false,
        "The shape kind the canvas edits: collision, navigation or occlusion.",
    ),
    param("polygon", "integer", false, "The polygon the canvas edits."),
    param(
        "cut_image",
        "string",
        false,
        "The image the Tileset from image form cuts (project-relative or absolute).",
    ),
];

/// The tileset editor's view-state method.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.tileset_editor",
            tool: "tileset_editor",
            description: "Reads or sets the 2D tab's Tileset editor view state: the tileset the atlas shows, the \
                selected tile, the shape kind and polygon the canvas edits, and the image the Tileset from image \
                form cuts (with its last preview). View state only: nothing reaches the undo stack. Edit tile \
                data with editor.tileset_tile_edit. Errors in data.mode2d_error: mode2d_bad_params, mode2d_no_map.",
            params: VIEW_PARAMS,
            result: "{ tileset, tileset_index, tile, tile_count, shape, polygon, cut: { image, tile_size, auto_grid, \
                preview }, error }",
            mutating: false,
            permission: Permission::Read,
        },
        tileset_editor as Handler,
    )]
}

#[cfg(test)]
#[path = "tileset_editor_tests.rs"]
mod tests;
