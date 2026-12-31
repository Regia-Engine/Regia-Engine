// SPDX-License-Identifier: MPL-2.0
//! Interactive docked 2D UV editor panel (`Panel::UvEditor`, WLD-19, ADR-14250, ADR-14893).
//!
//! - Renders beside the 3D viewport in the editor dock tree.
//! - Every user-visible string is localized via `tr!`, every color comes from
//!   [`crate::theme::tokens`], every button/toggle uses [`crate::agent_parity`] helpers, and
//!   every numeric/text input is keyboard-reachable and labelled (`labelled_by`).
//! - Per-frame work is bounded: [`UvPanelCache`] caches islands, stretch, overlap, bowties and
//!   tile summaries keyed by `(doc_identity, doc_revision, active_channel)`, and does zero mesh
//!   work when no modeling document is open.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};

use egui::{Align2, FontId, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Vec2 as EguiVec2, WidgetType};
use regia_core::math::Vec2;
use regia_ecs::prelude::*;

use crate::agent_parity::{
    UV_ALIGN, UV_AUTO_UNWRAP, UV_CHANNEL_ADD, UV_CHANNEL_COPY, UV_CHANNEL_DELETE, UV_CHANNEL_SELECT,
    UV_CHANNEL_SET_RENDER, UV_CONVERT_MODEL, UV_DISTRIBUTE, UV_PACK, UV_PREVIEW_CLEAR, UV_PROJECT, UV_SAVE,
    UV_SEAM_CLEAR, UV_SEAM_CUT, UV_SEAM_FROM_ISLANDS, UV_SEAM_MARK, UV_SEAM_SEW, UV_SPLIT_BOWTIES,
    UV_SPLIT_TRIANGLES, UV_TRANSFORM_APPLY, UV_UNWRAP_ISLANDS, UV_VIEW_TOGGLE, action_button_text,
    action_enabled, action_toggle,
};
use crate::modeling::ModelingDocument;
use crate::theme::ThemeTokens;

use super::{
    ASYNC_UNWRAP_TRIANGLE_THRESHOLD, DEFAULT_CHECKER_TILES, DEFAULT_UNWRAP_ANGLE_DEG, DEFAULT_UV_MARGIN,
    MAX_CHECKER_TILES, MAX_UV_MARGIN, MIN_CHECKER_TILES, PackExtendedOptions, PackMode, UnwrapMethod,
    UvAlign, UvAlignAnchor, UvAsyncJob, UvChannelInit, UvChannelSummary, UvDistribute, UvEditorState,
    UvError, UvIsland, UvOverlapStats, UvPivotMode, UvProjectMode, UvSelectMode, UvStretchStats,
    UvTransformOptions, UvTransformParams, ops, tools,
};

static NEXT_DRAG_ID: AtomicU64 = AtomicU64::new(1);

fn next_drag_id() -> u64 {
    NEXT_DRAG_ID.fetch_add(1, Ordering::Relaxed)
}

/// Cached per-revision UV diagnostics and island list for [`uv_editor_panel`] so idle frames do
/// zero mesh scanning.
#[derive(Resource, Debug, Default, Clone)]
pub struct UvPanelCache {
    key: Option<(u64, u64, usize)>,
    islands: Vec<UvIsland>,
    summary: Option<UvChannelSummary>,
    stretch: UvStretchStats,
    overlap: UvOverlapStats,
    bowties: Vec<u32>,
    tiles: Vec<u32>,
    recomputes: u64,
    canvas_paints: u64,
}

impl UvPanelCache {
    /// Number of times the cache recomputed mesh diagnostics (increments only when document
    /// identity, revision or active channel changes).
    #[must_use]
    pub const fn recomputes(&self) -> u64 {
        self.recomputes
    }

    /// Number of times the 2D UV canvas painted.
    #[must_use]
    pub const fn canvas_paints(&self) -> u64 {
        self.canvas_paints
    }

    fn ensure_fresh(&mut self, doc: &ModelingDocument, active_channel: usize) {
        let want = (doc.identity(), doc.revision(), active_channel);
        if self.key == Some(want) {
            return;
        }
        self.key = Some(want);
        self.recomputes += 1;
        if let Some(uvs) = doc.uv_channel(active_channel) {
            self.islands = ops::find_islands(doc.mesh(), uvs);
            self.summary = Some(ops::channel_summary(doc.mesh(), uvs, active_channel));
            self.stretch = tools::compute_stretch_stats(doc.mesh(), uvs);
            self.overlap = tools::compute_overlap_stats(doc.mesh(), uvs);
            self.bowties = tools::find_bowtie_vertices(doc.mesh(), uvs);
            self.tiles = tools::tiles_used(doc.mesh(), uvs);
        } else {
            self.islands.clear();
            self.summary = None;
            self.stretch = UvStretchStats::default();
            self.overlap = UvOverlapStats::default();
            self.bowties.clear();
            self.tiles.clear();
        }
    }
}

/// Transient tool parameter inputs for the UV editor panel (pure UI state, off the undo stack).
#[derive(Resource, Debug, Clone)]
pub struct UvPanelUiState {
    /// Selected auto-unwrap / unwrap algorithm (`Fast`, `AngleBased`, `Conformal`).
    pub unwrap_method: UnwrapMethod,
    /// Angle threshold in degrees for angle-based auto unwrap.
    pub angle_limit_deg: f32,
    /// Island gutter margin in UV units.
    pub margin: f32,
    /// Packing mode (`Repack`, `Fit`, `Stack`).
    pub pack_mode: PackMode,
    /// Rotate islands when repacking.
    pub pack_rotate: bool,
    /// Equalize texel density when repacking.
    pub pack_rescale: bool,
    /// Allow mirroring flipped islands when repacking.
    pub pack_mirror: bool,
    /// Keep each island in its current UV tile when packing.
    pub pack_keep_tile: bool,
    /// Projection mode (`Planar`, `Box`, `Cylinder`).
    pub project_mode: UvProjectMode,
    /// Normalize projected UVs to `[0, 1]^2`.
    pub project_fit: bool,
    /// Alignment anchor (`SelectionBounds`, `TileBounds`, `LastSelected`).
    pub align_anchor: UvAlignAnchor,
    /// Numeric transform translation `[du, dv]`.
    pub translate: [f32; 2],
    /// Numeric transform rotation in degrees.
    pub rotate_deg: f32,
    /// Numeric transform scale `[su, sv]`.
    pub scale: [f32; 2],
    /// Numeric transform pivot mode.
    pub pivot_mode: UvPivotMode,
    /// Interpret `translate` as absolute pivot destination.
    pub transform_absolute: bool,
    /// Project-relative `.model.ron` path for the Save bar.
    pub save_path: String,
    /// Checker preview density slider value.
    pub preview_density: f32,
    /// Active pointer drag id for coalesced UV transforms.
    active_drag_id: Option<u64>,
    /// Previous pointer UV coordinate during an active drag transform.
    drag_last_uv: Option<[f32; 2]>,
    /// Start screen position of an active box-select marquee.
    box_select_start: Option<Pos2>,
}

impl Default for UvPanelUiState {
    fn default() -> Self {
        Self {
            unwrap_method: UnwrapMethod::Fast,
            angle_limit_deg: DEFAULT_UNWRAP_ANGLE_DEG,
            margin: DEFAULT_UV_MARGIN,
            pack_mode: PackMode::Repack,
            pack_rotate: true,
            pack_rescale: true,
            pack_mirror: false,
            pack_keep_tile: false,
            project_mode: UvProjectMode::Box,
            project_fit: true,
            align_anchor: UvAlignAnchor::SelectionBounds,
            translate: [0.0, 0.0],
            rotate_deg: 0.0,
            scale: [1.0, 1.0],
            pivot_mode: UvPivotMode::SelectionCenter,
            transform_absolute: false,
            save_path: "assets/models/untitled.model.ron".to_owned(),
            preview_density: DEFAULT_CHECKER_TILES,
            active_drag_id: None,
            drag_last_uv: None,
            box_select_start: None,
        }
    }
}

/// Deferred panel action queued during egui draw and executed against `&mut World` after drawing.
enum UiAction {
    ConvertModel,
    SelectChannel(usize),
    AddChannel(UvChannelInit),
    CopyChannel,
    DeleteChannel,
    SetRenderChannel,
    SaveModel(String),
    CutSeams,
    SewSeams,
    MarkSeams,
    ClearSeamsAll,
    SeamsFromIslands,
    SplitTriangles,
    SplitBowties,
    AutoUnwrap,
    CancelAsyncUnwrap,
    UnwrapIslands,
    Project,
    ToggleProjectionGizmo,
    Pack,
    Align(UvAlign),
    Distribute(UvDistribute),
    ApplyTransform,
    ClearPreviews,
    FrameAll,
    FrameSelection,
    Nudge([f32; 2]),
    DragTransform([f32; 2], u64),
    EndDrag,
    SetSelectMode(UvSelectMode),
    ApplyCheckerPreview(bool, f32),
}

/// Renders the docked 2D UV editor panel (`Panel::UvEditor`).
#[tracing::instrument(target = "regia_editor", skip_all, name = "uv_editor_panel")]
pub fn uv_editor_panel(ui: &mut egui::Ui, world: &mut World) {
    let tokens = crate::theme::tokens(world).clone();
    if !world.contains_resource::<ModelingDocument>() {
        if let Some(mut state) = world.get_resource_mut::<UvEditorState>() {
            state.canvas_focused = false;
        }
        ui.vertical_centered(|ui| {
            ui.add_space(ui.spacing().item_spacing.y * 2.0);
            ui.label(tr!(
                "ed-uv-editor-empty-title",
                "No model document is open in the UV Editor."
            ));
            ui.weak(tr!(
                "ed-uv-editor-empty-hint",
                "Open a .model.ron or mesh asset via Edit UV layout in the Content Browser, or create a model in Modeling mode."
            ));
        });
        return;
    }

    // Ensure state, UI settings and cache exist, and refresh cached diagnostics only on revision change.
    let mut state = world.remove_resource::<UvEditorState>().unwrap_or_default();
    state.open = true;
    let mut ui_state = world.remove_resource::<UvPanelUiState>().unwrap_or_default();
    let mut cache = world.remove_resource::<UvPanelCache>().unwrap_or_default();

    let (doc_channel_count, doc_path, doc_dirty, doc_seams_len, doc_tri_count) = {
        let doc = world.resource::<ModelingDocument>();
        let ch_count = doc.uv_channel_count();
        if ch_count > 0 && state.active_channel >= ch_count {
            state.active_channel = ch_count - 1;
        }
        if let Some(p) = doc.document_path()
            && ui_state.save_path == "assets/models/untitled.model.ron"
        {
            ui_state.save_path = p.to_owned();
        }
        cache.ensure_fresh(doc, state.active_channel);
        (
            ch_count,
            doc.document_path().map(str::to_owned),
            doc.dirty(),
            doc.uv_seams().len(),
            doc.mesh().triangles.len(),
        )
    };
    ui_state.preview_density = state.checker_tiles;

    let async_progress = world
        .get_resource::<UvAsyncJob>()
        .filter(|j| j.is_running())
        .map(UvAsyncJob::progress);

    let mut actions: Vec<UiAction> = Vec::new();

    // 1. Read-only banner (imported non-model mesh).
    if state.read_only {
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(
                tokens.accents.unsaved,
                tr!(
                    "ed-uv-editor-readonly-banner",
                    "Read-only imported mesh preview. Convert to a model document to edit and save UVs."
                ),
            );
            let convert = action_button_text(
                ui,
                &UV_CONVERT_MODEL,
                &tr!("ed-uv-editor-convert-model", "Convert to model document"),
            );
            if convert.clicked() {
                actions.push(UiAction::ConvertModel);
            }
        });
        ui.separator();
    }

    // 2. Top channel switcher + Save bar.
    let editable = !state.read_only;
    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!("ed-uv-editor-channels-heading", "Channels:"));
        for idx in 0..doc_channel_count {
            let label = if idx == 0 {
                tr!("ed-uv-editor-channel-render", "UV0 (Render)")
            } else {
                tr!("ed-uv-editor-channel-nth", "UV{ $idx }", idx = idx)
            };
            let mut active = state.active_channel == idx;
            let resp = action_toggle(ui, &UV_CHANNEL_SELECT, &mut active);
            let resp = crate::a11y_audit::name(resp, WidgetType::Button, &label);
            if resp.clicked() && state.active_channel != idx {
                actions.push(UiAction::SelectChannel(idx));
            }
            ui.label(label);
        }
        if action_enabled(
            ui,
            editable && doc_channel_count < regia_asset_pipeline::modeling_document::MAX_UV_CHANNELS,
            &UV_CHANNEL_ADD,
            Some(tr!("ed-uv-editor-channel-add", "Add")),
        )
        .clicked()
        {
            actions.push(UiAction::AddChannel(UvChannelInit::Box));
        }
        if action_enabled(
            ui,
            editable
                && doc_channel_count > 0
                && doc_channel_count < regia_asset_pipeline::modeling_document::MAX_UV_CHANNELS,
            &UV_CHANNEL_COPY,
            Some(tr!("ed-uv-editor-channel-copy", "Copy")),
        )
        .clicked()
        {
            actions.push(UiAction::CopyChannel);
        }
        if action_enabled(
            ui,
            editable && state.active_channel > 0,
            &UV_CHANNEL_DELETE,
            Some(tr!("ed-uv-editor-channel-delete", "Delete")),
        )
        .clicked()
        {
            actions.push(UiAction::DeleteChannel);
        }
        if action_enabled(
            ui,
            editable && state.active_channel > 0,
            &UV_CHANNEL_SET_RENDER,
            Some(tr!("ed-uv-editor-channel-set-render", "Set Render")),
        )
        .clicked()
        {
            actions.push(UiAction::SetRenderChannel);
        }
        ui.weak(tr!(
            "ed-uv-editor-lightmap-note",
            "(Lightmap UV2 is baker-owned and not edited here)"
        ));
    });

    ui.horizontal_wrapped(|ui| {
        let save_lbl = ui.label(tr!("ed-uv-editor-save-path-label", "Model path:"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut ui_state.save_path)
                .desired_width(ui.spacing().text_edit_width * 0.9),
        )
        .labelled_by(save_lbl.id);
        let save_text = if doc_dirty {
            tr!("ed-uv-editor-save-dirty", "Save *")
        } else {
            tr!("ed-uv-editor-save", "Save")
        };
        if action_enabled(ui, editable, &UV_SAVE, Some(save_text)).clicked() {
            actions.push(UiAction::SaveModel(ui_state.save_path.clone()));
        }
        if let Some(ref p) = doc_path {
            ui.weak(p.as_str());
        }
    });

    ui.separator();

    // 3. Selection mode, display toggles & 3D level preview controls.
    ui.horizontal_wrapped(|ui| {
        ui.weak(tr!("ed-uv-editor-select-label", "Select:"));
        for mode in UvSelectMode::ALL {
            let text = match mode {
                UvSelectMode::Vertex => tr!("ed-uv-editor-mode-vertex", "Vertex"),
                UvSelectMode::Edge => tr!("ed-uv-editor-mode-edge", "Edge"),
                UvSelectMode::Triangle => tr!("ed-uv-editor-mode-triangle", "Tri"),
                UvSelectMode::Island => tr!("ed-uv-editor-mode-island", "Island"),
                UvSelectMode::Mesh => tr!("ed-uv-editor-mode-mesh", "Mesh"),
            };
            let selected = state.selection.mode == mode;
            let resp = action_button_text(
                ui,
                &UV_VIEW_TOGGLE,
                &if selected { format!("[{text}]") } else { text },
            );
            if resp.clicked() {
                actions.push(UiAction::SetSelectMode(mode));
            }
        }
        ui.separator();
        let grid_lbl = tr!("ed-uv-editor-toggle-grid", "Grid");
        let _ = crate::a11y_audit::name(
            action_toggle(ui, &UV_VIEW_TOGGLE, &mut state.view.show_grid).on_hover_text(&grid_lbl),
            WidgetType::Checkbox,
            &grid_lbl,
        );
        ui.label(grid_lbl);

        let rulers_lbl = tr!("ed-uv-editor-toggle-rulers", "Rulers");
        let _ = crate::a11y_audit::name(
            action_toggle(ui, &UV_VIEW_TOGGLE, &mut state.view.show_rulers).on_hover_text(&rulers_lbl),
            WidgetType::Checkbox,
            &rulers_lbl,
        );
        ui.label(rulers_lbl);

        let seams_lbl = tr!("ed-uv-editor-toggle-seams", "Seams");
        let _ = crate::a11y_audit::name(
            action_toggle(ui, &UV_VIEW_TOGGLE, &mut state.view.show_seams).on_hover_text(&seams_lbl),
            WidgetType::Checkbox,
            &seams_lbl,
        );
        ui.label(seams_lbl);

        let stretch_lbl = tr!("ed-uv-editor-toggle-stretch", "Stretch");
        let _ = crate::a11y_audit::name(
            action_toggle(ui, &UV_VIEW_TOGGLE, &mut state.view.show_stretch).on_hover_text(&stretch_lbl),
            WidgetType::Checkbox,
            &stretch_lbl,
        );
        ui.label(stretch_lbl);

        let overlap_lbl = tr!("ed-uv-editor-toggle-overlap", "Overlap");
        let _ = crate::a11y_audit::name(
            action_toggle(ui, &UV_VIEW_TOGGLE, &mut state.view.show_overlap).on_hover_text(&overlap_lbl),
            WidgetType::Checkbox,
            &overlap_lbl,
        );
        ui.label(overlap_lbl);

        let snap_lbl = tr!("ed-uv-editor-toggle-snap", "Snap");
        let _ = crate::a11y_audit::name(
            action_toggle(ui, &UV_VIEW_TOGGLE, &mut state.view.snap_to_grid).on_hover_text(&snap_lbl),
            WidgetType::Checkbox,
            &snap_lbl,
        );
        ui.label(snap_lbl);

        if action_button_text(
            ui,
            &UV_VIEW_TOGGLE,
            &tr!("ed-uv-editor-frame-all", "Frame All (A)"),
        )
        .clicked()
        {
            actions.push(UiAction::FrameAll);
        }
        if action_button_text(
            ui,
            &UV_VIEW_TOGGLE,
            &tr!("ed-uv-editor-frame-sel", "Frame Sel (F)"),
        )
        .clicked()
        {
            actions.push(UiAction::FrameSelection);
        }

        ui.separator();
        let mut checker_on = state.checker_preview;
        let checker_lbl = tr!("ed-uv-editor-checker-preview", "3D Checker");
        if action_toggle(ui, &UV_VIEW_TOGGLE, &mut checker_on)
            .on_hover_text(&checker_lbl)
            .changed()
        {
            actions.push(UiAction::ApplyCheckerPreview(
                checker_on,
                ui_state.preview_density,
            ));
        }
        ui.label(checker_lbl);

        let dens_lbl = ui.label(tr!("ed-uv-editor-checker-density", "Density:"));
        let dens_resp = ui
            .add(
                egui::DragValue::new(&mut ui_state.preview_density)
                    .range(MIN_CHECKER_TILES..=MAX_CHECKER_TILES)
                    .speed(0.5),
            )
            .labelled_by(dens_lbl.id);
        if dens_resp.changed() {
            actions.push(UiAction::ApplyCheckerPreview(
                state.checker_preview,
                ui_state.preview_density,
            ));
        }
        if action_button_text(
            ui,
            &UV_PREVIEW_CLEAR,
            &tr!("ed-uv-editor-clear-previews", "Clear Previews"),
        )
        .clicked()
        {
            actions.push(UiAction::ClearPreviews);
        }
    });

    if let Some(progress) = async_progress {
        ui.horizontal(|ui| {
            ui.add(egui::ProgressBar::new(progress).show_percentage());
            if action_button_text(ui, &UV_AUTO_UNWRAP, &tr!("ed-uv-editor-cancel-unwrap", "Cancel")).clicked()
            {
                actions.push(UiAction::CancelAsyncUnwrap);
            }
        });
    }

    ui.separator();

    // 4. Split body: left tools column + right 2D UV canvas.
    let available = ui.available_size();
    let tools_width = (available.x * 0.30).clamp(210.0, 300.0);
    let body_height = (available.y - ui.spacing().interact_size.y * 1.6).max(160.0);

    ui.horizontal_top(|ui| {
        ui.allocate_ui_with_layout(
            EguiVec2::new(tools_width, body_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("uv_editor_tools_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        draw_tools_column(
                            ui,
                            &mut ui_state,
                            editable,
                            state.projection_gizmo.active,
                            doc_tri_count,
                            &mut actions,
                        );
                    });
            },
        );
        ui.separator();
        let canvas_size = EguiVec2::new(ui.available_width().max(120.0), body_height);
        draw_uv_canvas(
            ui,
            CanvasDrawCtx {
                world,
                tokens: &tokens,
                state: &mut state,
                ui_state: &mut ui_state,
                cache: &mut cache,
                canvas_size,
                editable,
            },
            &mut actions,
        );
    });

    ui.separator();

    // 5. Status footer (stats + warning / error).
    ui.horizontal_wrapped(|ui| {
        ui.weak(tr!(
            "ed-uv-editor-stats-line",
            "Islands: { $islands } | Seams: { $seams } | Stretch: { $stretch } | Overlap: { $overlap } | Bowties: { $bowties }",
            islands = cache.islands.len(),
            seams = doc_seams_len,
            stretch = format!("{:.3}", cache.stretch.mean_deviation),
            overlap = cache.overlap.overlapping_triangles.len(),
            bowties = cache.bowties.len()
        ));
        if !cache.tiles.is_empty() {
            let tile_str = cache
                .tiles
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            ui.weak(tr!("ed-uv-editor-tiles-line", "Tiles: { $tiles }", tiles = tile_str));
        }
        if let Some(ref warn) = state.last_warning {
            ui.colored_label(tokens.accents.unsaved, warn.as_str());
        }
        if let Some(ref err) = state.last_error {
            ui.colored_label(tokens.accents.error_text, err.message.as_str());
        }
    });

    // Re-insert resources before executing deferred world actions.
    world.insert_resource(state);
    world.insert_resource(ui_state);
    world.insert_resource(cache);

    for action in actions {
        run_panel_action(world, action);
    }
}

fn draw_tools_column(
    ui: &mut egui::Ui,
    ui_state: &mut UvPanelUiState,
    editable: bool,
    proj_gizmo_active: bool,
    doc_tri_count: usize,
    actions: &mut Vec<UiAction>,
) {
    // Seams & Split
    ui.strong(tr!("ed-uv-editor-section-seams", "Seams & Split"));
    ui.horizontal_wrapped(|ui| {
        if action_enabled(ui, editable, &UV_SEAM_CUT, Some(tr!("ed-uv-editor-cut", "Cut"))).clicked() {
            actions.push(UiAction::CutSeams);
        }
        if action_enabled(ui, editable, &UV_SEAM_SEW, Some(tr!("ed-uv-editor-sew", "Sew"))).clicked() {
            actions.push(UiAction::SewSeams);
        }
        if action_enabled(
            ui,
            editable,
            &UV_SPLIT_TRIANGLES,
            Some(tr!("ed-uv-editor-split-tris", "Split Tris")),
        )
        .clicked()
        {
            actions.push(UiAction::SplitTriangles);
        }
        if action_enabled(
            ui,
            editable,
            &UV_SPLIT_BOWTIES,
            Some(tr!("ed-uv-editor-split-bowties", "Split Bowties")),
        )
        .clicked()
        {
            actions.push(UiAction::SplitBowties);
        }
    });
    ui.horizontal_wrapped(|ui| {
        if action_enabled(
            ui,
            editable,
            &UV_SEAM_MARK,
            Some(tr!("ed-uv-editor-mark-seams", "Mark")),
        )
        .clicked()
        {
            actions.push(UiAction::MarkSeams);
        }
        if action_enabled(
            ui,
            editable,
            &UV_SEAM_CLEAR,
            Some(tr!("ed-uv-editor-clear-seams", "Clear")),
        )
        .clicked()
        {
            actions.push(UiAction::ClearSeamsAll);
        }
        if action_enabled(
            ui,
            editable,
            &UV_SEAM_FROM_ISLANDS,
            Some(tr!("ed-uv-editor-seams-from-islands", "From Islands")),
        )
        .clicked()
        {
            actions.push(UiAction::SeamsFromIslands);
        }
    });

    ui.separator();

    // Unwrap & Project
    ui.strong(tr!("ed-uv-editor-section-unwrap", "Unwrap & Project"));
    ui.horizontal_wrapped(|ui| {
        for method in [
            UnwrapMethod::Fast,
            UnwrapMethod::Foil,
            UnwrapMethod::AngleBased,
            UnwrapMethod::Conformal,
        ] {
            let label = match method {
                UnwrapMethod::Fast => tr!("ed-uv-editor-unwrap-fast", "Fast"),
                UnwrapMethod::Foil => tr!("ed-uv-editor-unwrap-foil", "Foil"),
                UnwrapMethod::AngleBased => tr!("ed-uv-editor-unwrap-angle", "Angle"),
                UnwrapMethod::Conformal => tr!("ed-uv-editor-unwrap-conformal", "Conformal"),
            };
            let shown = if ui_state.unwrap_method == method {
                format!("[{label}]")
            } else {
                label
            };
            if action_button_text(ui, &UV_VIEW_TOGGLE, &shown).clicked() {
                ui_state.unwrap_method = method;
            }
        }
    });
    ui.horizontal(|ui| {
        let ang_lbl = ui.label(tr!("ed-uv-editor-angle-label", "Angle°:"));
        ui.add(
            egui::DragValue::new(&mut ui_state.angle_limit_deg)
                .range(1.0..=180.0)
                .speed(1.0),
        )
        .labelled_by(ang_lbl.id);
        let mar_lbl = ui.label(tr!("ed-uv-editor-margin-label", "Margin:"));
        ui.add(
            egui::DragValue::new(&mut ui_state.margin)
                .range(0.0..=MAX_UV_MARGIN)
                .speed(0.002),
        )
        .labelled_by(mar_lbl.id);
    });
    ui.horizontal_wrapped(|ui| {
        let auto_lbl = if doc_tri_count > ASYNC_UNWRAP_TRIANGLE_THRESHOLD {
            tr!("ed-uv-editor-auto-unwrap-bg", "Auto Unwrap (Async)")
        } else {
            tr!("ed-uv-editor-auto-unwrap", "Auto Unwrap")
        };
        if action_enabled(ui, editable, &UV_AUTO_UNWRAP, Some(auto_lbl)).clicked() {
            actions.push(UiAction::AutoUnwrap);
        }
        if action_enabled(
            ui,
            editable,
            &UV_UNWRAP_ISLANDS,
            Some(tr!("ed-uv-editor-unwrap-keep-seams", "Unwrap (Keep Seams)")),
        )
        .clicked()
        {
            actions.push(UiAction::UnwrapIslands);
        }
    });
    ui.horizontal_wrapped(|ui| {
        for mode in [UvProjectMode::Planar, UvProjectMode::Box, UvProjectMode::Cylinder] {
            let label = match mode {
                UvProjectMode::Planar => tr!("ed-uv-editor-proj-planar", "Planar"),
                UvProjectMode::Box => tr!("ed-uv-editor-proj-box", "Box"),
                UvProjectMode::Cylinder => tr!("ed-uv-editor-proj-cylinder", "Cylinder"),
            };
            let shown = if ui_state.project_mode == mode {
                format!("[{label}]")
            } else {
                label
            };
            if action_button_text(ui, &UV_VIEW_TOGGLE, &shown).clicked() {
                ui_state.project_mode = mode;
            }
        }
        let fit_lbl = tr!("ed-uv-editor-proj-fit", "Fit");
        action_toggle(ui, &UV_VIEW_TOGGLE, &mut ui_state.project_fit).on_hover_text(&fit_lbl);
        ui.label(fit_lbl);
        if action_enabled(
            ui,
            editable,
            &UV_PROJECT,
            Some(tr!("ed-uv-editor-project-apply", "Project")),
        )
        .clicked()
        {
            actions.push(UiAction::Project);
        }
        let gizmo_lbl = tr!("ed-uv-editor-proj-gizmo", "3D Gizmo");
        let gizmo_shown = if proj_gizmo_active {
            format!("[{gizmo_lbl}]")
        } else {
            gizmo_lbl
        };
        if action_button_text(ui, &UV_VIEW_TOGGLE, &gizmo_shown).clicked() {
            actions.push(UiAction::ToggleProjectionGizmo);
        }
    });

    ui.separator();

    // Pack
    ui.strong(tr!("ed-uv-editor-section-pack", "Pack"));
    ui.horizontal_wrapped(|ui| {
        for mode in [PackMode::Repack, PackMode::Fit, PackMode::Stack] {
            let label = match mode {
                PackMode::Repack => tr!("ed-uv-editor-pack-repack", "Repack"),
                PackMode::Fit => tr!("ed-uv-editor-pack-fit", "Fit"),
                PackMode::Stack => tr!("ed-uv-editor-pack-stack", "Stack"),
            };
            let shown = if ui_state.pack_mode == mode {
                format!("[{label}]")
            } else {
                label
            };
            if action_button_text(ui, &UV_VIEW_TOGGLE, &shown).clicked() {
                ui_state.pack_mode = mode;
            }
        }
    });
    ui.horizontal_wrapped(|ui| {
        let rot_lbl = tr!("ed-uv-editor-pack-rotate", "Rotate");
        action_toggle(ui, &UV_VIEW_TOGGLE, &mut ui_state.pack_rotate).on_hover_text(&rot_lbl);
        ui.label(rot_lbl);
        let res_lbl = tr!("ed-uv-editor-pack-rescale", "Rescale");
        action_toggle(ui, &UV_VIEW_TOGGLE, &mut ui_state.pack_rescale).on_hover_text(&res_lbl);
        ui.label(res_lbl);
        let mir_lbl = tr!("ed-uv-editor-pack-mirror", "Mirror");
        action_toggle(ui, &UV_VIEW_TOGGLE, &mut ui_state.pack_mirror).on_hover_text(&mir_lbl);
        ui.label(mir_lbl);
        let tile_lbl = tr!("ed-uv-editor-pack-keep-tile", "Keep Tile");
        action_toggle(ui, &UV_VIEW_TOGGLE, &mut ui_state.pack_keep_tile).on_hover_text(&tile_lbl);
        ui.label(tile_lbl);
    });
    if action_enabled(
        ui,
        editable,
        &UV_PACK,
        Some(tr!("ed-uv-editor-pack-apply", "Pack Islands")),
    )
    .clicked()
    {
        actions.push(UiAction::Pack);
    }

    ui.separator();

    // Align & Distribute
    ui.strong(tr!("ed-uv-editor-section-align", "Align & Distribute"));
    ui.horizontal_wrapped(|ui| {
        for (mode, label) in [
            (UvAlign::Left, tr!("ed-uv-editor-align-left", "Left")),
            (UvAlign::CenterH, tr!("ed-uv-editor-align-ch", "Ctr H")),
            (UvAlign::Right, tr!("ed-uv-editor-align-right", "Right")),
            (UvAlign::Bottom, tr!("ed-uv-editor-align-bottom", "Bottom")),
            (UvAlign::CenterV, tr!("ed-uv-editor-align-cv", "Ctr V")),
            (UvAlign::Top, tr!("ed-uv-editor-align-top", "Top")),
        ] {
            if action_enabled(ui, editable, &UV_ALIGN, Some(label)).clicked() {
                actions.push(UiAction::Align(mode));
            }
        }
    });
    ui.horizontal_wrapped(|ui| {
        let anchor_label = match ui_state.align_anchor {
            UvAlignAnchor::SelectionBounds => tr!("ed-uv-editor-anchor-sel", "Anchor: Selection"),
            UvAlignAnchor::TileBounds => tr!("ed-uv-editor-anchor-tile", "Anchor: Tile"),
            UvAlignAnchor::LastSelected => tr!("ed-uv-editor-anchor-last", "Anchor: Last"),
        };
        if action_button_text(ui, &UV_VIEW_TOGGLE, &anchor_label).clicked() {
            ui_state.align_anchor = match ui_state.align_anchor {
                UvAlignAnchor::SelectionBounds => UvAlignAnchor::TileBounds,
                UvAlignAnchor::TileBounds => UvAlignAnchor::LastSelected,
                UvAlignAnchor::LastSelected => UvAlignAnchor::SelectionBounds,
            };
        }
    });
    ui.horizontal_wrapped(|ui| {
        for (mode, label) in [
            (UvDistribute::Horizontal, tr!("ed-uv-editor-dist-h", "Dist H")),
            (UvDistribute::Vertical, tr!("ed-uv-editor-dist-v", "Dist V")),
            (
                UvDistribute::HorizontalCenters,
                tr!("ed-uv-editor-dist-hc", "Ctr H"),
            ),
            (
                UvDistribute::VerticalCenters,
                tr!("ed-uv-editor-dist-vc", "Ctr V"),
            ),
        ] {
            if action_enabled(ui, editable, &UV_DISTRIBUTE, Some(label)).clicked() {
                actions.push(UiAction::Distribute(mode));
            }
        }
    });

    ui.separator();

    // Numeric Transform
    ui.strong(tr!("ed-uv-editor-section-transform", "Transform"));
    ui.horizontal(|ui| {
        let du = ui.label(tr!("ed-uv-editor-tx-du", "U:"));
        ui.add(egui::DragValue::new(&mut ui_state.translate[0]).speed(0.01))
            .labelled_by(du.id);
        let dv = ui.label(tr!("ed-uv-editor-tx-dv", "V:"));
        ui.add(egui::DragValue::new(&mut ui_state.translate[1]).speed(0.01))
            .labelled_by(dv.id);
    });
    ui.horizontal(|ui| {
        let rot = ui.label(tr!("ed-uv-editor-tx-rot", "Rot°:"));
        ui.add(egui::DragValue::new(&mut ui_state.rotate_deg).speed(1.0))
            .labelled_by(rot.id);
        let su = ui.label(tr!("ed-uv-editor-tx-su", "sU:"));
        ui.add(egui::DragValue::new(&mut ui_state.scale[0]).speed(0.02))
            .labelled_by(su.id);
        let sv = ui.label(tr!("ed-uv-editor-tx-sv", "sV:"));
        ui.add(egui::DragValue::new(&mut ui_state.scale[1]).speed(0.02))
            .labelled_by(sv.id);
    });
    ui.horizontal_wrapped(|ui| {
        let pivot_lbl = match ui_state.pivot_mode {
            UvPivotMode::SelectionCenter => tr!("ed-uv-editor-pivot-sel", "Pivot: Sel"),
            UvPivotMode::IslandCenters => tr!("ed-uv-editor-pivot-island", "Pivot: Islands"),
            UvPivotMode::Origin => tr!("ed-uv-editor-pivot-origin", "Pivot: Origin"),
            UvPivotMode::Custom(_) => tr!("ed-uv-editor-pivot-custom", "Pivot: Custom"),
        };
        if action_button_text(ui, &UV_VIEW_TOGGLE, &pivot_lbl).clicked() {
            ui_state.pivot_mode = match ui_state.pivot_mode {
                UvPivotMode::SelectionCenter => UvPivotMode::IslandCenters,
                UvPivotMode::IslandCenters => UvPivotMode::Origin,
                UvPivotMode::Origin | UvPivotMode::Custom(_) => UvPivotMode::SelectionCenter,
            };
        }
        let abs_lbl = tr!("ed-uv-editor-tx-abs", "Abs");
        action_toggle(ui, &UV_VIEW_TOGGLE, &mut ui_state.transform_absolute).on_hover_text(&abs_lbl);
        ui.label(abs_lbl);
        if action_enabled(
            ui,
            editable,
            &UV_TRANSFORM_APPLY,
            Some(tr!("ed-uv-editor-tx-apply", "Apply")),
        )
        .clicked()
        {
            actions.push(UiAction::ApplyTransform);
        }
    });
}

struct CanvasDrawCtx<'a> {
    world: &'a World,
    tokens: &'a ThemeTokens,
    state: &'a mut UvEditorState,
    ui_state: &'a mut UvPanelUiState,
    cache: &'a mut UvPanelCache,
    canvas_size: EguiVec2,
    editable: bool,
}

fn draw_uv_canvas(ui: &mut egui::Ui, ctx: CanvasDrawCtx<'_>, actions: &mut Vec<UiAction>) {
    let CanvasDrawCtx {
        world,
        tokens,
        state,
        ui_state,
        cache,
        canvas_size,
        editable,
    } = ctx;
    let _span = tracing::trace_span!(target: "regia_editor", "uv_canvas_paint").entered();
    let (rect, response) = ui.allocate_exact_size(canvas_size, Sense::click_and_drag());
    let response = crate::a11y_audit::name(
        response,
        WidgetType::Other,
        &tr!("ed-uv-editor-canvas-name", "2D UV Layout Canvas"),
    );
    if response.clicked() || response.drag_started() {
        response.request_focus();
    }
    state.canvas_focused = response.has_focus() || response.hovered();

    let rect_min = Vec2::new(rect.min.x, rect.min.y);
    let rect_size = Vec2::new(rect.width(), rect.height());

    // Keyboard input while the 2D canvas has focus (level-viewport hotkeys stay disabled).
    if response.has_focus() {
        ui.input(|i| {
            let shift = i.modifiers.shift;
            if i.key_pressed(egui::Key::F) {
                actions.push(UiAction::FrameSelection);
            }
            if i.key_pressed(egui::Key::A) {
                actions.push(UiAction::FrameAll);
            }
            if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                state.view.zoom_at(1.25, state.view.center);
            }
            if i.key_pressed(egui::Key::Minus) {
                state.view.zoom_at(0.8, state.view.center);
            }
            if i.key_pressed(egui::Key::Num1) {
                actions.push(UiAction::SetSelectMode(UvSelectMode::Vertex));
            }
            if i.key_pressed(egui::Key::Num2) {
                actions.push(UiAction::SetSelectMode(UvSelectMode::Edge));
            }
            if i.key_pressed(egui::Key::Num3) {
                actions.push(UiAction::SetSelectMode(UvSelectMode::Triangle));
            }
            if i.key_pressed(egui::Key::Num4) {
                actions.push(UiAction::SetSelectMode(UvSelectMode::Island));
            }
            if i.key_pressed(egui::Key::Num5) {
                actions.push(UiAction::SetSelectMode(UvSelectMode::Mesh));
            }
            if i.key_pressed(egui::Key::Enter) && editable {
                actions.push(UiAction::ApplyTransform);
            }
            let step = if state.view.snap_to_grid {
                1.0 / state.view.grid_subdivisions.max(1) as f32
            } else {
                0.02 / state.view.zoom.max(0.25)
            };
            let arrow_dir = if i.key_pressed(egui::Key::ArrowLeft) {
                Some([-1.0f32, 0.0])
            } else if i.key_pressed(egui::Key::ArrowRight) {
                Some([1.0, 0.0])
            } else if i.key_pressed(egui::Key::ArrowUp) {
                Some([0.0, 1.0])
            } else if i.key_pressed(egui::Key::ArrowDown) {
                Some([0.0, -1.0])
            } else {
                None
            };
            if let Some(dir) = arrow_dir {
                if shift && editable {
                    actions.push(UiAction::Nudge([dir[0] * step, dir[1] * step]));
                } else {
                    state.view.center[0] += dir[0] * step * 2.0;
                    state.view.center[1] += dir[1] * step * 2.0;
                }
            }
        });
    }

    // Pointer pan (middle or secondary drag) and scroll zoom toward pointer.
    if response.dragged_by(egui::PointerButton::Middle) || response.dragged_by(egui::PointerButton::Secondary)
    {
        let d = response.drag_delta();
        state.view.pan_by_screen_delta(Vec2::new(d.x, d.y), rect_size);
    }
    if response.hovered() {
        let scroll_y = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll_y.abs() > 0.1
            && let Some(pos) = response.hover_pos()
        {
            let anchor = state
                .view
                .screen_to_uv(Vec2::new(pos.x, pos.y), rect_min, rect_size);
            let factor = if scroll_y > 0.0 { 1.15 } else { 1.0 / 1.15 };
            state.view.zoom_at(factor, anchor);
        }
    }

    let doc = world.resource::<ModelingDocument>();
    let mesh = doc.mesh();
    let uvs = doc.uv_channel(state.active_channel);

    // Primary click picking & drag transform / box select.
    if let Some(uvs) = uvs {
        let modifiers = ui.input(|i| i.modifiers);
        if response.clicked_by(egui::PointerButton::Primary)
            && let Some(pos) = response.interact_pointer_pos()
        {
            let p = Vec2::new(pos.x, pos.y);
            if !modifiers.shift && !modifiers.ctrl && !modifiers.command {
                state.selection.clear();
            }
            let remove = modifiers.ctrl || modifiers.command;
            match state.selection.mode {
                UvSelectMode::Vertex => {
                    if let Some(v) = ops::pick_uv_vertex(uvs, &state.view, rect_min, rect_size, p, 10.0) {
                        if remove {
                            state.selection.vertices.remove(&v);
                        } else {
                            state.selection.vertices.insert(v);
                        }
                    }
                }
                UvSelectMode::Edge => {
                    if let Some(e) = tools::pick_uv_edge(mesh, uvs, &state.view, rect_min, rect_size, p, 8.0)
                    {
                        if remove {
                            state.selection.edges.remove(&e);
                        } else {
                            state.selection.edges.insert(e);
                        }
                    }
                }
                UvSelectMode::Triangle => {
                    if let Some(t) = tools::pick_uv_triangle(mesh, uvs, &state.view, rect_min, rect_size, p) {
                        if remove {
                            state.selection.triangles.remove(&t);
                        } else {
                            state.selection.triangles.insert(t);
                        }
                    }
                }
                UvSelectMode::Island => {
                    if let Some(id) =
                        ops::pick_uv_island(mesh, uvs, &cache.islands, &state.view, rect_min, rect_size, p)
                    {
                        if remove {
                            state.selection.islands.remove(&id);
                        } else {
                            state.selection.islands.insert(id);
                        }
                    }
                }
                UvSelectMode::Mesh => {
                    if remove {
                        state.selection.clear();
                    } else {
                        state.selection.islands = (0..cache.islands.len()).collect();
                    }
                }
            }
        }

        let has_sel = !state.selection.islands.is_empty() || !state.selection.vertices.is_empty();
        if response.drag_started_by(egui::PointerButton::Primary)
            && let Some(pos) = response.interact_pointer_pos()
        {
            if editable && has_sel && !modifiers.shift {
                ui_state.active_drag_id = Some(next_drag_id());
                ui_state.drag_last_uv = Some(state.view.screen_to_uv(
                    Vec2::new(pos.x, pos.y),
                    rect_min,
                    rect_size,
                ));
                ui_state.box_select_start = None;
            } else {
                ui_state.box_select_start = Some(pos);
                ui_state.active_drag_id = None;
            }
        }
        if response.dragged_by(egui::PointerButton::Primary)
            && let Some(pos) = response.interact_pointer_pos()
            && let (Some(drag_id), Some(last_uv)) = (ui_state.active_drag_id, ui_state.drag_last_uv)
        {
            let cur = state
                .view
                .screen_to_uv(Vec2::new(pos.x, pos.y), rect_min, rect_size);
            let delta = [cur[0] - last_uv[0], cur[1] - last_uv[1]];
            if delta[0].abs() > 1e-6 || delta[1].abs() > 1e-6 {
                ui_state.drag_last_uv = Some(cur);
                actions.push(UiAction::DragTransform(delta, drag_id));
            }
        }
        if response.drag_stopped_by(egui::PointerButton::Primary) {
            if ui_state.active_drag_id.take().is_some() {
                ui_state.drag_last_uv = None;
                actions.push(UiAction::EndDrag);
            }
            if let (Some(start), Some(end)) =
                (ui_state.box_select_start.take(), response.interact_pointer_pos())
            {
                let verts = ops::box_select_uv_vertices(
                    uvs,
                    &state.view,
                    rect_min,
                    rect_size,
                    Vec2::new(start.x, start.y),
                    Vec2::new(end.x, end.y),
                );
                if !modifiers.shift {
                    state.selection.clear();
                }
                match state.selection.mode {
                    UvSelectMode::Island => {
                        let vset: BTreeSet<u32> = verts.into_iter().collect();
                        for isl in &cache.islands {
                            if isl.vertices.iter().any(|v| vset.contains(v)) {
                                state.selection.islands.insert(isl.id);
                            }
                        }
                    }
                    _ => {
                        state.selection.vertices.extend(verts);
                    }
                }
            }
        }
    }

    // Paint the 2D UV canvas using theme tokens only.
    cache.canvas_paints += 1;
    let painter = ui.painter_at(rect);
    let to_pos = |uv: [f32; 2]| -> Pos2 {
        let p = state.view.uv_to_screen(uv, rect_min, rect_size);
        Pos2::new(p.x, p.y)
    };

    painter.rect_filled(rect, 0.0, tokens.well);

    // Tile 1001 checker backdrop.
    if state.view.show_checker_backdrop {
        let cells = 8usize;
        let step = 1.0 / cells as f32;
        let light = tokens.panel;
        let dark = tokens.well;
        let tile_range = if state.view.tile_background { -1..=2 } else { 0..=0 };
        for tv in tile_range.clone() {
            for tu in tile_range.clone() {
                for cy in 0..cells {
                    for cx in 0..cells {
                        if (cx + cy).is_multiple_of(2) {
                            let u0 = tu as f32 + cx as f32 * step;
                            let v0 = tv as f32 + cy as f32 * step;
                            let a = to_pos([u0, v0 + step]);
                            let b = to_pos([u0 + step, v0]);
                            painter.rect_filled(Rect::from_two_pos(a, b), 0.0, light);
                        } else if tu == 0 && tv == 0 {
                            let u0 = cx as f32 * step;
                            let v0 = cy as f32 * step;
                            let a = to_pos([u0, v0 + step]);
                            let b = to_pos([u0 + step, v0]);
                            painter.rect_filled(Rect::from_two_pos(a, b), 0.0, dark);
                        }
                    }
                }
            }
        }
    }

    // Subdivided grid lines inside [0, 1]^2.
    if state.view.show_grid {
        let subs = state.view.grid_subdivisions.max(1);
        let minor = Stroke::new(1.0, tokens.overlay.grid_minor);
        for i in 1..subs {
            let t = i as f32 / subs as f32;
            painter.line_segment([to_pos([t, 0.0]), to_pos([t, 1.0])], minor);
            painter.line_segment([to_pos([0.0, t]), to_pos([1.0, t])], minor);
        }
    }

    // Tile 1001 outline and tile label.
    let tile_rect = Rect::from_two_pos(to_pos([0.0, 1.0]), to_pos([1.0, 0.0]));
    painter.rect_stroke(
        tile_rect,
        0.0,
        Stroke::new(1.5, tokens.overlay.grid_major),
        StrokeKind::Inside,
    );
    painter.text(
        tile_rect.left_top() + EguiVec2::new(4.0, 2.0),
        Align2::LEFT_TOP,
        "1001",
        FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
        tokens.overlay.grid_major,
    );

    // Draw mesh triangles, stretch/overlap fills, selection, seams and vertices.
    if let Some(uvs) = uvs {
        let wire = Stroke::new(1.0, tokens.overlay.selection_outline.gamma_multiply(0.55));
        let sel_fill = tokens.accents.select.gamma_multiply(0.28);
        let selected_island_tris: BTreeSet<u32> = state
            .selection
            .islands
            .iter()
            .filter_map(|&id| cache.islands.get(id))
            .flat_map(|isl| isl.triangles.iter().copied())
            .collect();

        for (t, tri) in mesh.triangles.iter().enumerate() {
            let t_u32 = t as u32;
            let pts = [
                to_pos(uvs[tri[0] as usize]),
                to_pos(uvs[tri[1] as usize]),
                to_pos(uvs[tri[2] as usize]),
            ];
            let mut fill = None;
            if state.view.show_stretch
                && let Some(&s) = cache.stretch.per_triangle.get(t)
            {
                let mag = s.abs().clamp(0.0, 1.0);
                if mag > 0.05 {
                    let base = if s < 0.0 {
                        tokens.accents.select
                    } else {
                        tokens.accents.alert
                    };
                    fill = Some(base.gamma_multiply(0.15 + 0.50 * mag));
                }
            }
            if state.view.show_overlap && cache.overlap.overlapping_triangles.contains(&t_u32) {
                fill = Some(tokens.accents.alert.gamma_multiply(0.55));
            } else if selected_island_tris.contains(&t_u32) || state.selection.triangles.contains(&t_u32) {
                fill = Some(sel_fill);
            }
            if let Some(color) = fill {
                painter.add(Shape::convex_polygon(pts.to_vec(), color, Stroke::NONE));
            }
            painter.line_segment([pts[0], pts[1]], wire);
            painter.line_segment([pts[1], pts[2]], wire);
            painter.line_segment([pts[2], pts[0]], wire);
        }

        // Marked seams as high-contrast thick strokes.
        if state.view.show_seams {
            let seam_stroke = Stroke::new(2.5, tokens.accents.unsaved);
            for &(a, b) in doc.uv_seams() {
                if let (Some(&ua), Some(&ub)) = (uvs.get(a as usize), uvs.get(b as usize)) {
                    painter.line_segment([to_pos(ua), to_pos(ub)], seam_stroke);
                }
            }
        }

        // Selected edges.
        if !state.selection.edges.is_empty() {
            let edge_stroke = Stroke::new(2.5, tokens.accents.select);
            for &(a, b) in &state.selection.edges {
                if let (Some(&ua), Some(&ub)) = (uvs.get(a as usize), uvs.get(b as usize)) {
                    painter.line_segment([to_pos(ua), to_pos(ub)], edge_stroke);
                }
            }
        }

        // Selected vertices.
        for &v in &state.selection.vertices {
            if let Some(&uv) = uvs.get(v as usize) {
                painter.circle_filled(to_pos(uv), 3.5, tokens.accents.active);
            }
        }
    }

    // Numbered rulers along top and left edges.
    if state.view.show_rulers {
        let ruler_color = tokens.overlay.grid_major;
        for step in 0..=4 {
            let val = step as f32 * 0.25;
            let p_u = to_pos([val, 0.0]);
            if p_u.x >= rect.min.x + 20.0 && p_u.x <= rect.max.x - 16.0 {
                painter.text(
                    Pos2::new(p_u.x, rect.min.y + 2.0),
                    Align2::CENTER_TOP,
                    format!("{val:.2}"),
                    FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
                    ruler_color,
                );
            }
            let p_v = to_pos([0.0, val]);
            if p_v.y >= rect.min.y + 14.0 && p_v.y <= rect.max.y - 10.0 {
                painter.text(
                    Pos2::new(rect.min.x + 2.0, p_v.y),
                    Align2::LEFT_CENTER,
                    format!("{val:.2}"),
                    FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
                    ruler_color,
                );
            }
        }
    }

    // Active box-select marquee.
    if let (Some(start), Some(curr)) = (ui_state.box_select_start, response.interact_pointer_pos()) {
        let mrect = Rect::from_two_pos(start, curr);
        painter.rect_filled(mrect, 0.0, tokens.accents.select.gamma_multiply(0.15));
        painter.rect_stroke(
            mrect,
            0.0,
            Stroke::new(1.0, tokens.accents.select),
            StrokeKind::Inside,
        );
    }
}

fn record_result<T>(world: &mut World, res: Result<T, UvError>) {
    let mut state = world.get_resource_or_insert_with(UvEditorState::default);
    state.last_error = res.err();
}

fn run_panel_action(world: &mut World, action: UiAction) {
    let ui_state = world
        .get_resource::<UvPanelUiState>()
        .cloned()
        .unwrap_or_default();
    match action {
        UiAction::ConvertModel => {
            let r = super::convert_readonly_to_model(world);
            record_result(world, r);
        }
        UiAction::SelectChannel(ch) => {
            let r = super::select_channel(world, ch);
            record_result(world, r);
        }
        UiAction::AddChannel(init) => {
            let r = super::add_channel(world, init);
            record_result(world, r);
        }
        UiAction::CopyChannel => {
            let r = super::copy_channel(world, None);
            record_result(world, r);
        }
        UiAction::DeleteChannel => {
            let r = super::delete_channel(world, None);
            record_result(world, r);
        }
        UiAction::SetRenderChannel => {
            let ch = world
                .get_resource::<UvEditorState>()
                .map_or(0, |s| s.active_channel);
            let r = super::set_render_channel(world, ch);
            record_result(world, r);
        }
        UiAction::SaveModel(rel) => {
            let root = world
                .get_resource::<crate::agent_ext::EditorProject>()
                .and_then(|p| p.root.clone());
            let r = match root {
                Some(root) => super::save_model_ron(world, &rel, &root.join(&rel)),
                None => Err(UvError::new(super::codes::IO_ERROR, "no open project root")),
            };
            record_result(world, r);
        }
        UiAction::CutSeams => {
            let r = super::cut_seams(world, None, None);
            record_result(world, r);
        }
        UiAction::SewSeams => {
            let r = super::sew_seams(world, None, None);
            record_result(world, r);
        }
        UiAction::MarkSeams => {
            let r = super::mark_seams(world, None);
            record_result(world, r);
        }
        UiAction::ClearSeamsAll => {
            let r = super::clear_seams(world, None, true);
            record_result(world, r);
        }
        UiAction::SeamsFromIslands => {
            let r = super::seams_from_islands(world, None);
            record_result(world, r);
        }
        UiAction::SplitTriangles => {
            let r = super::split_triangles(world, None, None);
            record_result(world, r);
        }
        UiAction::SplitBowties => {
            let r = super::split_bowties(world, None, None);
            record_result(world, r);
        }
        UiAction::AutoUnwrap => {
            let tri_count = world
                .get_resource::<ModelingDocument>()
                .map_or(0, |d| d.mesh().triangles.len());
            if tri_count > ASYNC_UNWRAP_TRIANGLE_THRESHOLD {
                let r = super::start_async_auto_unwrap(
                    world,
                    None,
                    ui_state.unwrap_method,
                    ui_state.angle_limit_deg,
                    ui_state.margin,
                );
                record_result(world, r);
            } else {
                let r = super::auto_unwrap(
                    world,
                    None,
                    ui_state.unwrap_method,
                    ui_state.angle_limit_deg,
                    ui_state.margin,
                );
                record_result(world, r);
            }
        }
        UiAction::CancelAsyncUnwrap => {
            if let Some(mut job) = world.get_resource_mut::<UvAsyncJob>() {
                job.cancel();
            }
        }
        UiAction::UnwrapIslands => {
            let r = super::unwrap_islands(world, None, None, ui_state.unwrap_method);
            record_result(world, r);
        }
        UiAction::Project => {
            let r = super::project(world, None, None, ui_state.project_mode, ui_state.project_fit);
            record_result(world, r);
        }
        UiAction::ToggleProjectionGizmo => {
            let active = world
                .get_resource::<UvEditorState>()
                .is_some_and(|s| s.projection_gizmo.active);
            if active {
                super::close_projection_gizmo(world);
            } else {
                let r = super::open_projection_gizmo(
                    world,
                    ui_state.project_mode,
                    None,
                    None,
                    ui_state.project_fit,
                );
                record_result(world, r);
            }
        }
        UiAction::Pack => {
            let r = super::pack_extended(
                world,
                None,
                None,
                PackExtendedOptions {
                    mode: ui_state.pack_mode,
                    margin: ui_state.margin,
                    margin_px: None,
                    texture_size: 1024,
                    rotate: ui_state.pack_rotate,
                    rescale: ui_state.pack_rescale,
                    allow_mirror: ui_state.pack_mirror,
                    keep_tile: ui_state.pack_keep_tile,
                    all_if_none: true,
                    bounds: [0.0, 0.0, 1.0, 1.0],
                },
            );
            record_result(world, r);
        }
        UiAction::Align(mode) => {
            let r = super::align_with_anchor(world, None, None, None, mode, ui_state.align_anchor);
            record_result(world, r);
        }
        UiAction::Distribute(mode) => {
            let r = super::distribute(world, None, None, mode);
            record_result(world, r);
        }
        UiAction::ApplyTransform => {
            let r = super::transform_with_pivot(
                world,
                None,
                None,
                None,
                UvTransformOptions {
                    params: UvTransformParams {
                        translate: ui_state.translate,
                        rotate_deg: ui_state.rotate_deg,
                        scale: ui_state.scale,
                        pivot: None,
                    },
                    pivot_mode: ui_state.pivot_mode,
                    absolute: ui_state.transform_absolute,
                    drag_id: None,
                },
            );
            record_result(world, r);
        }
        UiAction::ClearPreviews => {
            super::clear_all_level_previews(world);
        }
        UiAction::FrameAll => {
            let bounds = world
                .get_resource::<UvPanelCache>()
                .and_then(|c| c.summary.as_ref())
                .map_or(([0.0, 0.0], [1.0, 1.0]), |s| (s.bounds_min, s.bounds_max));
            let mut state = world.get_resource_or_insert_with(UvEditorState::default);
            state.view.frame_bounds(bounds.0, bounds.1);
        }
        UiAction::FrameSelection => {
            let bounds = {
                let state = world.get_resource::<UvEditorState>();
                let cache = world.get_resource::<UvPanelCache>();
                let doc = world.get_resource::<ModelingDocument>();
                match (state, cache, doc) {
                    (Some(st), Some(c), Some(d)) => {
                        let mut bmin = [f32::INFINITY; 2];
                        let mut bmax = [f32::NEG_INFINITY; 2];
                        for &id in &st.selection.islands {
                            if let Some(isl) = c.islands.get(id) {
                                bmin[0] = bmin[0].min(isl.bounds_min[0]);
                                bmin[1] = bmin[1].min(isl.bounds_min[1]);
                                bmax[0] = bmax[0].max(isl.bounds_max[0]);
                                bmax[1] = bmax[1].max(isl.bounds_max[1]);
                            }
                        }
                        if let Some(uvs) = d.uv_channel(st.active_channel) {
                            for &v in &st.selection.vertices {
                                if let Some(&uv) = uvs.get(v as usize) {
                                    bmin[0] = bmin[0].min(uv[0]);
                                    bmin[1] = bmin[1].min(uv[1]);
                                    bmax[0] = bmax[0].max(uv[0]);
                                    bmax[1] = bmax[1].max(uv[1]);
                                }
                            }
                        }
                        if bmin[0].is_finite() {
                            (bmin, bmax)
                        } else {
                            ([0.0, 0.0], [1.0, 1.0])
                        }
                    }
                    _ => ([0.0, 0.0], [1.0, 1.0]),
                }
            };
            let mut state = world.get_resource_or_insert_with(UvEditorState::default);
            state.view.frame_bounds(bounds.0, bounds.1);
        }
        UiAction::Nudge(delta) => {
            let r = super::transform(
                world,
                None,
                None,
                None,
                UvTransformParams {
                    translate: delta,
                    ..Default::default()
                },
                None,
            );
            record_result(world, r);
        }
        UiAction::DragTransform(delta, drag_id) => {
            let r = super::transform(
                world,
                None,
                None,
                None,
                UvTransformParams {
                    translate: delta,
                    ..Default::default()
                },
                Some(drag_id),
            );
            record_result(world, r);
        }
        UiAction::EndDrag => {
            super::sync_selection_to_3d(world);
        }
        UiAction::SetSelectMode(mode) => {
            world
                .get_resource_or_insert_with(UvEditorState::default)
                .selection
                .mode = mode;
        }
        UiAction::ApplyCheckerPreview(on, density) => {
            let r = super::set_checker_preview(world, on, Some(density));
            record_result(world, r);
        }
    }
}
