// SPDX-License-Identifier: MPL-2.0
//! The Sprite Clip editor panel (`Panel::SpriteClip`, ADR-13688): build 2D sprite frame
//! animations from sheet cells, reorder frames in a virtualized strip, retime per-frame
//! durations on a proportional timeline, preview playback, and assign clips to 2D sprite
//! entities.
//!
//! All clip edits route through [`super::edit_clip`] (single global undo stack with coalescing
//! on duration and grid drags), while selection, zoom, grid cursor, and playback preview remain
//! view state off the undo stack.

use std::path::{Path, PathBuf};

use egui::{Color32, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use regia_2d::atlas::AtlasSource;
use regia_2d::frame_clip::{MAX_FRAME_DURATION_MS, SpriteClip};
use regia_2d::{ClipFrame, Sprite};
use regia_ecs::prelude::*;

use super::{
    ClipChange, ClipDoc, ClipPreview, DEFAULT_FRAME_MS, SpriteClipEditor, assign_clip, edit_clip, new_clip,
    open_clip, row_frames, save_clip, seek_preview, set_preview_playing, tick_preview,
};
use crate::a11y_audit;
use crate::canvas_keys;
use crate::selection::Selection;
use crate::theme::{ThemeTokens, ui_tokens};

/// Largest sheet image decoded for editor preview (64 MiB).
const MAX_SHEET_IMAGE_BYTES: u64 = 64 << 20;
/// Maximum delta time applied to the editor preview per frame (ms).
const MAX_PREVIEW_DT_MS: u64 = 100;
/// Default timeline scale in points per 100 milliseconds.
const DEFAULT_TIMELINE_ZOOM: f32 = 80.0;
/// Minimum timeline scale in points per 100 milliseconds.
const MIN_TIMELINE_ZOOM: f32 = 20.0;
/// Maximum timeline scale in points per 100 milliseconds.
const MAX_TIMELINE_ZOOM: f32 = 300.0;
/// Frame duration keyboard step without Shift (ms).
const DURATION_KEY_STEP_MS: u32 = 10;
/// Frame duration keyboard step with Shift (ms).
const DURATION_KEY_COARSE_MS: u32 = 50;
/// Width of one frame chip in the virtualized strip (points).
const STRIP_CHIP_WIDTH: f32 = 76.0;
/// Height of one frame chip in the virtualized strip (points).
const STRIP_CHIP_HEIGHT: f32 = 76.0;
/// Gap between chips in the virtualized strip (points).
const STRIP_CHIP_GAP: f32 = 6.0;
/// Width of the timeline right-edge duration drag handle (points).
const TIMELINE_HANDLE_WIDTH: f32 = 10.0;
/// Minimum visual width of a frame block on the timeline (points).
const TIMELINE_MIN_BLOCK_WIDTH: f32 = 20.0;
/// Height of the timeline track area (points).
const TIMELINE_TRACK_HEIGHT: f32 = 38.0;
/// Side of one cell in the sheet grid picker (points).
const GRID_CELL_SIDE: f32 = 36.0;
/// Gap between cells in the sheet grid picker (points).
const GRID_CELL_GAP: f32 = 3.0;
/// Preview canvas side (points).
const PREVIEW_SIDE: f32 = 124.0;
/// Maximum grid dimension synthesized when no sheet texture is loaded.
const FALLBACK_MAX_GRID_AXIS: u32 = 64;

/// Decoded sprite sheet texture cached across frames so pixels are never reloaded per frame.
struct CachedSheet {
    sheet_path: String,
    size: [u32; 2],
    texture: Option<egui::TextureHandle>,
    error: Option<String>,
}

/// View-only panel state for the Sprite Clip editor (never goes on the undo stack).
#[derive(Resource)]
pub struct SpriteClipPanelState {
    /// Selected frame index in the strip and timeline.
    pub selected_frame: Option<usize>,
    /// Keyboard cursor cell `(column, row)` in the sheet grid picker.
    pub grid_cursor: (u32, u32),
    /// Duration assigned to newly added frames (ms).
    pub new_frame_duration_ms: u32,
    /// Sheet row index for the "Add row" control.
    pub add_row_index: u32,
    /// First column for the "Add row" control.
    pub add_row_first_col: u32,
    /// Number of cells to append in the "Add row" control.
    pub add_row_count: u32,
    /// Duration applied by the "Set all" button (ms).
    pub all_duration_ms: u32,
    /// Timeline zoom in points per 100 ms.
    pub timeline_zoom: f32,
    /// Active right-edge duration drag: `(frame_index, start_duration_ms, start_x)`.
    retime_drag: Option<(usize, u32, f32)>,
    /// Active frame strip drag-to-reorder source frame index.
    reorder_drag: Option<usize>,
    /// Editable sheet path draft.
    pub sheet_input: String,
    /// Last active clip path synced into `sheet_input`.
    synced_clip_path: Option<String>,
    /// Last clip `sheet` value synced into `sheet_input`.
    synced_sheet: String,
    /// Last informational status line.
    pub status: Option<String>,
    /// Last error line.
    pub error: Option<String>,
    /// Cached sheet texture for the active clip's `sheet` path.
    sheet_cache: Option<CachedSheet>,
    /// Number of strip chips laid out on the last draw (verifies virtualization).
    pub drawn_strip_frames: usize,
    /// Number of timeline blocks laid out on the last draw (verifies virtualization).
    pub drawn_timeline_frames: usize,
    /// Number of sheet grid cells laid out on the last draw (verifies virtualization).
    pub drawn_grid_cells: usize,
    /// Last egui frame number on which preview time was ticked.
    last_tick_frame: Option<u64>,
    /// Whether the panel's interactive frame strip or timeline was focused on the last draw.
    pub strip_focused: bool,
}

impl Default for SpriteClipPanelState {
    fn default() -> Self {
        Self {
            selected_frame: None,
            grid_cursor: (0, 0),
            new_frame_duration_ms: DEFAULT_FRAME_MS,
            add_row_index: 0,
            add_row_first_col: 0,
            add_row_count: 4,
            all_duration_ms: DEFAULT_FRAME_MS,
            timeline_zoom: DEFAULT_TIMELINE_ZOOM,
            retime_drag: None,
            reorder_drag: None,
            sheet_input: String::new(),
            synced_clip_path: None,
            synced_sheet: String::new(),
            status: None,
            error: None,
            sheet_cache: None,
            drawn_strip_frames: 0,
            drawn_timeline_frames: 0,
            drawn_grid_cells: 0,
            last_tick_frame: None,
            strip_focused: false,
        }
    }
}

/// Deferred panel action collected while drawing and applied to the world afterwards.
enum PanelAction {
    Open(String),
    New(String),
    Save,
    Edit(Vec<ClipChange>),
    Seek {
        time_ms: Option<u64>,
        frame: Option<usize>,
        step: Option<i64>,
    },
    SetPlaying(bool),
    AssignSelected,
    ReloadSheet,
}

/// Computes the sheet grid dimensions `(columns, rows)` for `clip` given an optional loaded
/// texture `sheet_size`.
#[must_use]
pub fn grid_dimensions(clip: &SpriteClip, sheet_size: Option<[u32; 2]>) -> (u32, u32) {
    let cw = clip.cell_width.max(1);
    let ch = clip.cell_height.max(1);
    let sx = clip.spacing[0];
    let sy = clip.spacing[1];
    let ox = clip.sheet_offset[0];
    let oy = clip.sheet_offset[1];
    let max_frame_col = clip.frames.iter().map(|f| f.column).max().unwrap_or(0);
    let max_frame_row = clip.frames.iter().map(|f| f.row).max().unwrap_or(0);

    if let Some([w, h]) = sheet_size {
        let axis_count = |size: u32, cell: u32, gap: u32, offset: u32| -> u32 {
            if size < offset.saturating_add(cell) {
                0
            } else {
                (size - offset - cell) / cell.saturating_add(gap).max(1) + 1
            }
        };
        let cols = axis_count(w, cw, sx, ox).max(1);
        let rows = axis_count(h, ch, sy, oy).max(1);
        (cols, rows)
    } else {
        let cols = max_frame_col.saturating_add(2).clamp(8, FALLBACK_MAX_GRID_AXIS);
        let rows = max_frame_row.saturating_add(2).clamp(4, FALLBACK_MAX_GRID_AXIS);
        (cols, rows)
    }
}

/// Computes UV coordinates in `[0, 1]` for a pixel rectangle `[x, y, w, h]` on a sheet of size
/// `[sheet_w, sheet_h]`.
#[must_use]
pub fn rect_to_uv(rect: [u32; 4], sheet_size: [u32; 2]) -> Rect {
    let sw = sheet_size[0].max(1) as f32;
    let sh = sheet_size[1].max(1) as f32;
    let u0 = (rect[0] as f32 / sw).clamp(0.0, 1.0);
    let v0 = (rect[1] as f32 / sh).clamp(0.0, 1.0);
    let u1 = (rect[0].saturating_add(rect[2]) as f32 / sw).clamp(u0, 1.0);
    let v1 = (rect[1].saturating_add(rect[3]) as f32 / sh).clamp(v0, 1.0);
    Rect::from_min_max(Pos2::new(u0, v0), Pos2::new(u1, v1))
}

/// Computes cumulative start times (ms) for every frame in `clip`, plus the total cycle length.
#[must_use]
pub fn cumulative_starts_ms(clip: &SpriteClip) -> (Vec<u64>, u64) {
    let mut starts = Vec::with_capacity(clip.frames.len());
    let mut acc = 0u64;
    for frame in &clip.frames {
        starts.push(acc);
        acc = acc.saturating_add(u64::from(frame.duration_ms));
    }
    (starts, acc)
}

/// Resolves a clip's `sheet` path to a concrete image file on disk. If `sheet` points to an
/// `.atlas.ron`, resolves the first sprite's source image relative to that atlas file.
fn resolve_sheet_image_path(root: &Path, sheet: &str) -> Option<PathBuf> {
    let trimmed = sheet.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = {
        let direct = root.join(trimmed);
        if direct.is_file() {
            direct
        } else {
            let under_assets = root.join("assets").join(trimmed);
            if under_assets.is_file() {
                under_assets
            } else {
                return None;
            }
        }
    };
    if candidate
        .to_string_lossy()
        .to_ascii_lowercase()
        .ends_with(".atlas.ron")
    {
        let text = std::fs::read_to_string(&candidate).ok()?;
        let atlas = AtlasSource::from_ron(&text).ok()?;
        let first = atlas.sprites.first()?;
        let parent = candidate.parent().unwrap_or(root);
        let img = parent.join(&first.image);
        return img.is_file().then_some(img);
    }
    Some(candidate)
}

/// Ensures `state.sheet_cache` matches `sheet` without decoding pixels on every frame.
fn sync_sheet_texture(
    ctx: &egui::Context,
    root: Option<&Path>,
    sheet: &str,
    state: &mut SpriteClipPanelState,
) {
    if state.sheet_cache.as_ref().is_some_and(|c| c.sheet_path == sheet) {
        return;
    }
    if sheet.trim().is_empty() {
        state.sheet_cache = Some(CachedSheet {
            sheet_path: String::new(),
            size: [0, 0],
            texture: None,
            error: None,
        });
        return;
    }
    let Some(root) = root else {
        state.sheet_cache = Some(CachedSheet {
            sheet_path: sheet.to_owned(),
            size: [0, 0],
            texture: None,
            error: None,
        });
        return;
    };
    let Some(image_path) = resolve_sheet_image_path(root, sheet) else {
        state.sheet_cache = Some(CachedSheet {
            sheet_path: sheet.to_owned(),
            size: [0, 0],
            texture: None,
            error: Some(tr!(
                "ed-sprite-clip-editor-sheet-not-found",
                "Sheet image not found: { $sheet }",
                sheet = sheet
            )),
        });
        return;
    };
    let meta = match std::fs::metadata(&image_path) {
        Ok(m) => m,
        Err(e) => {
            state.sheet_cache = Some(CachedSheet {
                sheet_path: sheet.to_owned(),
                size: [0, 0],
                texture: None,
                error: Some(e.to_string()),
            });
            return;
        }
    };
    if meta.len() > MAX_SHEET_IMAGE_BYTES {
        state.sheet_cache = Some(CachedSheet {
            sheet_path: sheet.to_owned(),
            size: [0, 0],
            texture: None,
            error: Some(tr!(
                "ed-sprite-clip-editor-sheet-too-large",
                "Sheet image exceeds the 64 MiB editor preview limit"
            )),
        });
        return;
    }
    let limit = ctx.input(|i| i.max_texture_side);
    match crate::mesh_source::load_texture_file(&image_path) {
        Ok(img) => {
            if (img.width as usize).max(img.height as usize) > limit {
                state.sheet_cache = Some(CachedSheet {
                    sheet_path: sheet.to_owned(),
                    size: [img.width, img.height],
                    texture: None,
                    error: Some(tr!(
                        "ed-sprite-clip-editor-sheet-gpu-limit",
                        "Sheet image exceeds the GPU texture limit"
                    )),
                });
                return;
            }
            let color_image = egui::ColorImage::from_rgba_unmultiplied(
                [img.width as usize, img.height as usize],
                &img.rgba,
            );
            let handle = ctx.load_texture(
                format!("sprite-clip-sheet:{sheet}"),
                color_image,
                egui::TextureOptions::NEAREST,
            );
            state.sheet_cache = Some(CachedSheet {
                sheet_path: sheet.to_owned(),
                size: [img.width, img.height],
                texture: Some(handle),
                error: None,
            });
        }
        Err(e) => {
            state.sheet_cache = Some(CachedSheet {
                sheet_path: sheet.to_owned(),
                size: [0, 0],
                texture: None,
                error: Some(e),
            });
        }
    }
}

/// Draws a single frame cell (textured if available, otherwise a theme-token schematic card) into
/// `rect`.
fn paint_cell_preview(
    painter: &egui::Painter,
    rect: Rect,
    clip: &SpriteClip,
    col: u32,
    row: u32,
    texture: Option<(&egui::TextureHandle, [u32; 2])>,
    tokens: &ThemeTokens,
) {
    painter.rect_filled(rect, 2.0, tokens.well);
    if let Some((tex, size)) = texture {
        let cell_rect = clip.cell_rect(col, row);
        let uv = rect_to_uv(cell_rect, size);
        // Preserve cell aspect ratio inside `rect`.
        let cw = clip.cell_width.max(1) as f32;
        let ch = clip.cell_height.max(1) as f32;
        let scale = (rect.width() / cw).min(rect.height() / ch);
        let draw_size = Vec2::new(cw * scale, ch * scale);
        let draw_rect = Rect::from_center_size(rect.center(), draw_size);
        painter.image(tex.id(), draw_rect, uv, Color32::WHITE);
    } else {
        // Checker pattern from theme tokens gives clear visual contrast without hardcoded colors.
        let half = rect.size() * 0.5;
        painter.rect_filled(Rect::from_min_size(rect.min, half), 0.0, tokens.shade);
        painter.rect_filled(Rect::from_min_size(rect.center(), half), 0.0, tokens.shade);
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            format!("{col},{row}"),
            egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
            tokens.text,
        );
    }
}

/// Draws the Sprite Clip editor panel (`Panel::SpriteClip`).
pub fn sprite_clip_panel(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::info_span!(target: "regia_editor", "sprite_clip_panel").entered();
    let tokens = ui_tokens(ui.ctx());

    // Ensure resources exist and pull panel view state out while drawing.
    world.get_resource_or_insert_with(SpriteClipEditor::default);
    let mut state = world
        .remove_resource::<SpriteClipPanelState>()
        .unwrap_or_default();

    // Advance playback preview once per drawn frame when playing.
    let frame_nr = ui.ctx().cumulative_frame_nr();
    let should_tick = state.last_tick_frame != Some(frame_nr)
        && world
            .get_resource::<SpriteClipEditor>()
            .is_some_and(|e| e.preview().playing && e.doc().is_some_and(|d| !d.clip.frames.is_empty()));
    if should_tick {
        state.last_tick_frame = Some(frame_nr);
        let dt_secs = ui.ctx().input(|i| i.stable_dt);
        let dt_ms = ((dt_secs.max(0.0) * 1000.0).round() as u64).min(MAX_PREVIEW_DT_MS);
        if dt_ms > 0 {
            tick_preview(world, dt_ms);
        }
        ui.ctx().request_repaint();
    }

    let project_root = crate::mesh_source::project_root(world);
    let selected_entity = world.get_resource::<Selection>().and_then(Selection::primary);
    let selected_has_sprite = selected_entity.is_some_and(|e| world.get::<Sprite>(e).is_some());

    let (mut path_input, open_paths, active_doc, preview, preview_frame) = {
        let editor = world.resource::<SpriteClipEditor>();
        (
            editor.path_input.clone(),
            editor.open_paths(),
            editor.doc().cloned(),
            editor.preview().clone(),
            editor.preview_frame(),
        )
    };

    // Keep sheet path draft synced when switching active clips, or when the clip's sheet
    // changes externally (undo/redo or agent call) while no unsaved local draft differs.
    let active_path = active_doc.as_ref().map(|d| d.path.clone());
    let active_sheet = active_doc.as_ref().map(|d| d.clip.sheet.as_str()).unwrap_or("");
    if state.synced_clip_path != active_path {
        state.synced_clip_path.clone_from(&active_path);
        state.synced_sheet = active_sheet.to_owned();
        state.sheet_input = active_sheet.to_owned();
        state.selected_frame = active_doc
            .as_ref()
            .filter(|d| !d.clip.frames.is_empty())
            .map(|_| 0);
        state.retime_drag = None;
        state.reorder_drag = None;
    } else if state.synced_sheet != active_sheet {
        if state.sheet_input == state.synced_sheet {
            state.sheet_input = active_sheet.to_owned();
        }
        state.synced_sheet = active_sheet.to_owned();
    }

    // Clamp selection when frames are removed or undone.
    if let Some(doc) = &active_doc {
        if doc.clip.frames.is_empty() {
            state.selected_frame = None;
        } else if let Some(sel) = state.selected_frame
            && sel >= doc.clip.frames.len()
        {
            state.selected_frame = Some(doc.clip.frames.len() - 1);
        }
        sync_sheet_texture(ui.ctx(), project_root.as_deref(), &doc.clip.sheet, &mut state);
    }

    let mut actions: Vec<PanelAction> = Vec::new();
    state.drawn_strip_frames = 0;
    state.drawn_timeline_frames = 0;
    state.drawn_grid_cells = 0;

    // File toolbar: open, new, save, switch open clips, assign to selected entity.
    draw_file_bar(
        ui,
        &mut path_input,
        &open_paths,
        active_doc.as_ref(),
        selected_entity,
        selected_has_sprite,
        &mut actions,
    );

    if let Some(err_msg) = &state.error {
        ui.colored_label(tokens.error, err_msg);
    } else if let Some(status_msg) = &state.status {
        ui.colored_label(tokens.muted, status_msg);
    }

    ui.separator();

    if let Some(doc) = &active_doc {
        // Keyboard handling for the active clip (frame select, reorder, retime, play/pause, seek, delete).
        handle_panel_keys(ui, doc, &preview, &mut state, &mut actions);

        // Clip settings bar (sheet, cell size, offset, spacing, looping).
        draw_settings_bar(ui, doc, &mut state, &mut actions);

        if let Some(sheet_err) = state.sheet_cache.as_ref().and_then(|c| c.error.as_deref()) {
            ui.colored_label(tokens.warn, sheet_err);
        }

        ui.separator();

        // Main workspace: top split (Preview + Playback | Sheet Grid Picker), bottom (Frame Strip + Timeline).
        egui::ScrollArea::vertical()
            .id_salt("sprite_clip_panel_body")
            .scroll_source(egui::scroll_area::ScrollSource {
                drag: egui::scroll_area::DragScroll::Never,
                ..Default::default()
            })
            .show(ui, |ui| {
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                        ui.set_min_width(PREVIEW_SIDE + 24.0);
                        draw_preview_pane(ui, doc, &preview, preview_frame, &state, &tokens, &mut actions);
                    });
                    ui.add_space(ui.spacing().item_spacing.x * 2.0);
                    ui.vertical(|ui| {
                        draw_grid_picker(ui, doc, preview_frame, &mut state, &tokens, &mut actions);
                    });
                });

                ui.separator();
                draw_frame_strip(ui, doc, preview_frame, &mut state, &tokens, &mut actions);

                ui.separator();
                draw_timeline(
                    ui,
                    doc,
                    &preview,
                    preview_frame,
                    &mut state,
                    &tokens,
                    &mut actions,
                );
            });
    } else {
        ui.add_space(ui.spacing().item_spacing.y * 2.0);
        ui.weak(tr!(
            "ed-sprite-clip-editor-empty-state",
            "Open a sprite clip (.data.ron) or enter a path and click New to start one."
        ));
    }

    // Write back edited path_input before applying actions (which may update path_input on open/new).
    world.resource_mut::<SpriteClipEditor>().path_input = path_input;

    apply_actions(world, &mut state, actions);
    world.insert_resource(state);
}

fn draw_file_bar(
    ui: &mut egui::Ui,
    path_input: &mut String,
    open_paths: &[String],
    active_doc: Option<&ClipDoc>,
    selected_entity: Option<Entity>,
    selected_has_sprite: bool,
    actions: &mut Vec<PanelAction>,
) {
    ui.horizontal_wrapped(|ui| {
        let path_label = tr!("ed-sprite-clip-editor-path-label", "Clip");
        ui.label(&path_label);
        let edit_resp = ui.add(
            crate::controls::floor_singleline(ui, path_input)
                .desired_width(220.0)
                .hint_text(tr!(
                    "ed-sprite-clip-editor-path-hint",
                    "assets/anim/walk.data.ron"
                )),
        );
        a11y_audit::name(edit_resp, egui::WidgetType::TextEdit, &path_label);

        if ui.button(tr!("ed-sprite-clip-editor-open", "Open")).clicked() && !path_input.trim().is_empty() {
            actions.push(PanelAction::Open(path_input.trim().to_owned()));
        }
        if ui.button(tr!("ed-sprite-clip-editor-new", "New")).clicked() && !path_input.trim().is_empty() {
            actions.push(PanelAction::New(path_input.trim().to_owned()));
        }

        let is_dirty = active_doc.is_some_and(ClipDoc::dirty);
        let save_label = if is_dirty {
            tr!("ed-sprite-clip-editor-save-dirty", "Save *")
        } else {
            tr!("ed-sprite-clip-editor-save", "Save")
        };
        if ui.add_enabled(is_dirty, egui::Button::new(save_label)).clicked() {
            actions.push(PanelAction::Save);
        }

        if open_paths.len() > 1 {
            let current_text = active_doc.map_or("", |d| d.path.as_str());
            let switch_label = tr!("ed-sprite-clip-editor-open-clips", "Open clips");
            let combo = egui::ComboBox::from_id_salt("sprite_clip_open_selector")
                .selected_text(current_text)
                .show_ui(ui, |ui| {
                    for p in open_paths {
                        if ui.selectable_label(p == current_text, p).clicked() && p != current_text {
                            actions.push(PanelAction::Open(p.clone()));
                        }
                    }
                });
            a11y_audit::name(combo.response, egui::WidgetType::ComboBox, &switch_label);
        }

        let assign_enabled = active_doc.is_some() && selected_entity.is_some();
        let assign_btn = ui.add_enabled(
            assign_enabled,
            egui::Button::new(tr!("ed-sprite-clip-editor-assign", "Assign to selected")),
        );
        let assign_tip = if selected_entity.is_none() {
            tr!(
                "ed-sprite-clip-editor-assign-tip-none",
                "Select a 2D sprite entity in the Outliner or Viewport first"
            )
        } else if !selected_has_sprite {
            tr!(
                "ed-sprite-clip-editor-assign-tip-no-sprite",
                "The selected entity has no Sprite component"
            )
        } else {
            tr!(
                "ed-sprite-clip-editor-assign-tip",
                "Attach a SpriteClipPlayer with this clip to the selected Sprite entity"
            )
        };
        if assign_btn.on_hover_text(assign_tip).clicked() {
            actions.push(PanelAction::AssignSelected);
        }
    });
}

fn draw_settings_bar(
    ui: &mut egui::Ui,
    doc: &ClipDoc,
    state: &mut SpriteClipPanelState,
    actions: &mut Vec<PanelAction>,
) {
    let clip = &doc.clip;
    ui.horizontal_wrapped(|ui| {
        let sheet_label = tr!("ed-sprite-clip-editor-sheet", "Sheet");
        ui.label(&sheet_label);
        let sheet_resp = ui.add(
            crate::controls::floor_singleline(ui, &mut state.sheet_input)
                .desired_width(180.0)
                .hint_text(tr!("ed-sprite-clip-editor-sheet-hint", "assets/sprites/hero.png")),
        );
        let committed = sheet_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        a11y_audit::name(sheet_resp, egui::WidgetType::TextEdit, &sheet_label);
        if (committed
            || ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-sprite-clip-editor-sheet-apply", "Set sheet"),
                ))
                .clicked())
            && state.sheet_input.trim() != clip.sheet
        {
            actions.push(PanelAction::Edit(vec![ClipChange::Sheet(
                state.sheet_input.trim().to_owned(),
            )]));
        }
        if ui
            .add(crate::controls::floor_button(
                ui,
                tr!("ed-sprite-clip-editor-sheet-reload", "Reload"),
            ))
            .clicked()
        {
            actions.push(PanelAction::ReloadSheet);
        }

        // Cell size [w, h]
        let mut cw = clip.cell_width;
        let mut ch = clip.cell_height;
        ui.label(tr!("ed-sprite-clip-editor-cell-size", "Cell"));
        let r_cw = ui.add(egui::DragValue::new(&mut cw).range(1..=4096));
        a11y_audit::named_drag_value(
            r_cw,
            &tr!("ed-sprite-clip-editor-cell-width", "Cell width"),
            f64::from(cw),
        );
        let r_ch = ui.add(egui::DragValue::new(&mut ch).range(1..=4096));
        a11y_audit::named_drag_value(
            r_ch,
            &tr!("ed-sprite-clip-editor-cell-height", "Cell height"),
            f64::from(ch),
        );
        if cw != clip.cell_width || ch != clip.cell_height {
            actions.push(PanelAction::Edit(vec![ClipChange::CellSize(cw, ch)]));
        }

        // Offset [x, y]
        let mut ox = clip.sheet_offset[0];
        let mut oy = clip.sheet_offset[1];
        ui.label(tr!("ed-sprite-clip-editor-offset", "Offset"));
        let r_ox = ui.add(egui::DragValue::new(&mut ox).range(0..=8192));
        a11y_audit::named_drag_value(
            r_ox,
            &tr!("ed-sprite-clip-editor-offset-x", "Sheet offset X"),
            f64::from(ox),
        );
        let r_oy = ui.add(egui::DragValue::new(&mut oy).range(0..=8192));
        a11y_audit::named_drag_value(
            r_oy,
            &tr!("ed-sprite-clip-editor-offset-y", "Sheet offset Y"),
            f64::from(oy),
        );
        if [ox, oy] != clip.sheet_offset {
            actions.push(PanelAction::Edit(vec![ClipChange::Offset([ox, oy])]));
        }

        // Spacing [x, y]
        let mut sx = clip.spacing[0];
        let mut sy = clip.spacing[1];
        ui.label(tr!("ed-sprite-clip-editor-spacing", "Spacing"));
        let r_sx = ui.add(egui::DragValue::new(&mut sx).range(0..=512));
        a11y_audit::named_drag_value(
            r_sx,
            &tr!("ed-sprite-clip-editor-spacing-x", "Cell spacing X"),
            f64::from(sx),
        );
        let r_sy = ui.add(egui::DragValue::new(&mut sy).range(0..=512));
        a11y_audit::named_drag_value(
            r_sy,
            &tr!("ed-sprite-clip-editor-spacing-y", "Cell spacing Y"),
            f64::from(sy),
        );
        if [sx, sy] != clip.spacing {
            actions.push(PanelAction::Edit(vec![ClipChange::Spacing([sx, sy])]));
        }

        // Loop toggle
        let mut looping = clip.looping;
        if ui
            .checkbox(&mut looping, tr!("ed-sprite-clip-editor-loop", "Loop"))
            .changed()
        {
            actions.push(PanelAction::Edit(vec![ClipChange::Looping(looping)]));
        }
    });
}

fn draw_preview_pane(
    ui: &mut egui::Ui,
    doc: &ClipDoc,
    preview: &ClipPreview,
    preview_frame: Option<usize>,
    state: &SpriteClipPanelState,
    tokens: &ThemeTokens,
    actions: &mut Vec<PanelAction>,
) {
    let clip = &doc.clip;
    ui.strong(tr!("ed-sprite-clip-editor-preview", "Preview"));

    let (rect, response) = ui.allocate_exact_size(Vec2::splat(PREVIEW_SIDE), Sense::click());
    let painter = ui.painter_at(rect);
    let tex = state
        .sheet_cache
        .as_ref()
        .and_then(|c| c.texture.as_ref().map(|t| (t, c.size)));

    if let Some(frame_idx) = preview_frame
        && let Some(frame) = clip.frames.get(frame_idx)
    {
        paint_cell_preview(&painter, rect, clip, frame.column, frame.row, tex, tokens);
        let spoken = tr!(
            "ed-sprite-clip-editor-preview-spoken",
            "Sprite clip preview frame { $frame }, cell { $col }, { $row }",
            frame = frame_idx + 1,
            col = frame.column,
            row = frame.row
        );
        a11y_audit::spoken_only(response, egui::WidgetType::Image, &spoken);
    } else {
        painter.rect_filled(rect, 2.0, tokens.well);
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            tr!("ed-sprite-clip-editor-no-frames", "No frames"),
            egui::FontId::proportional(12.0),
            tokens.muted,
        );
        let spoken = tr!(
            "ed-sprite-clip-editor-preview-empty-spoken",
            "Sprite clip preview, no frames"
        );
        a11y_audit::spoken_only(response, egui::WidgetType::Image, &spoken);
    }
    painter.rect_stroke(rect, 2.0, Stroke::new(1.0, tokens.line), StrokeKind::Inside);

    // Transport buttons
    let has_frames = !clip.frames.is_empty();
    ui.horizontal(|ui| {
        ui.add_enabled_ui(has_frames, |ui| {
            let first_label = tr!("ed-sprite-clip-editor-first-frame", "First frame");
            if a11y_audit::glyph_button(ui, "|<", &first_label).clicked() {
                actions.push(PanelAction::Seek {
                    time_ms: None,
                    frame: Some(0),
                    step: None,
                });
            }
            let prev_label = tr!("ed-sprite-clip-editor-prev-frame", "Previous frame");
            if a11y_audit::glyph_button(ui, "<", &prev_label).clicked() {
                actions.push(PanelAction::Seek {
                    time_ms: None,
                    frame: None,
                    step: Some(-1),
                });
            }
            let play_text = if preview.playing {
                tr!("ed-sprite-clip-editor-pause", "Pause")
            } else {
                tr!("ed-sprite-clip-editor-play", "Play")
            };
            if ui.button(play_text).clicked() {
                actions.push(PanelAction::SetPlaying(!preview.playing));
            }
            let next_label = tr!("ed-sprite-clip-editor-next-frame", "Next frame");
            if a11y_audit::glyph_button(ui, ">", &next_label).clicked() {
                actions.push(PanelAction::Seek {
                    time_ms: None,
                    frame: None,
                    step: Some(1),
                });
            }
            let last_label = tr!("ed-sprite-clip-editor-last-frame", "Last frame");
            if a11y_audit::glyph_button(ui, ">|", &last_label).clicked() {
                actions.push(PanelAction::Seek {
                    time_ms: None,
                    frame: Some(clip.frames.len().saturating_sub(1)),
                    step: None,
                });
            }
        });
    });

    // Playback readout
    let cycle_ms = clip.cycle_ms();
    let frame_num = preview_frame.map_or(0, |i| i + 1);
    ui.weak(tr!(
        "ed-sprite-clip-editor-preview-readout",
        "Frame { $current } / { $total } · { $time } / { $cycle } ms",
        current = frame_num,
        total = clip.frames.len(),
        time = preview.time_ms,
        cycle = cycle_ms
    ));
    if !clip.looping && cycle_ms > 0 && preview.time_ms >= cycle_ms {
        ui.weak(tr!("ed-sprite-clip-editor-finished", "Finished"));
    }
}

fn draw_grid_picker(
    ui: &mut egui::Ui,
    doc: &ClipDoc,
    preview_frame: Option<usize>,
    state: &mut SpriteClipPanelState,
    tokens: &ThemeTokens,
    actions: &mut Vec<PanelAction>,
) {
    let clip = &doc.clip;
    let sheet_size = state
        .sheet_cache
        .as_ref()
        .filter(|c| c.texture.is_some())
        .map(|c| c.size);
    let (cols, rows) = grid_dimensions(clip, sheet_size);

    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!("ed-sprite-clip-editor-sheet-grid", "Sheet grid"));
        ui.weak(tr!(
            "ed-sprite-clip-editor-grid-dims",
            "{ $cols } × { $rows }",
            cols = cols,
            rows = rows
        ));
        let dur_label = tr!("ed-sprite-clip-editor-new-frame-ms", "New frame ms");
        ui.label(&dur_label);
        let r_dur =
            ui.add(egui::DragValue::new(&mut state.new_frame_duration_ms).range(1..=MAX_FRAME_DURATION_MS));
        a11y_audit::named_drag_value(r_dur, &dur_label, f64::from(state.new_frame_duration_ms));
    });

    // Quick row-add bar
    ui.horizontal_wrapped(|ui| {
        let row_label = tr!("ed-sprite-clip-editor-add-row-index", "Row");
        ui.label(&row_label);
        let r_row = ui.add(egui::DragValue::new(&mut state.add_row_index).range(0..=rows.saturating_sub(1)));
        a11y_audit::named_drag_value(r_row, &row_label, f64::from(state.add_row_index));

        let col_label = tr!("ed-sprite-clip-editor-add-row-col", "From col");
        ui.label(&col_label);
        let r_col =
            ui.add(egui::DragValue::new(&mut state.add_row_first_col).range(0..=cols.saturating_sub(1)));
        a11y_audit::named_drag_value(r_col, &col_label, f64::from(state.add_row_first_col));

        let count_label = tr!("ed-sprite-clip-editor-add-row-count", "Count");
        ui.label(&count_label);
        let r_cnt = ui.add(egui::DragValue::new(&mut state.add_row_count).range(1..=256));
        a11y_audit::named_drag_value(r_cnt, &count_label, f64::from(state.add_row_count));

        if ui
            .button(tr!("ed-sprite-clip-editor-add-row-btn", "Add row"))
            .clicked()
        {
            let frames = row_frames(
                state.add_row_index,
                state.add_row_first_col,
                state.add_row_count,
                state.new_frame_duration_ms.max(1),
            );
            actions.push(PanelAction::Edit(vec![ClipChange::Insert(None, frames)]));
        }
    });

    // Clamp grid cursor to grid bounds.
    state.grid_cursor.0 = state.grid_cursor.0.min(cols.saturating_sub(1));
    state.grid_cursor.1 = state.grid_cursor.1.min(rows.saturating_sub(1));

    let active_cell = preview_frame
        .and_then(|i| clip.frames.get(i))
        .map(|f| (f.column, f.row));
    let tex = state
        .sheet_cache
        .as_ref()
        .and_then(|c| c.texture.as_ref().map(|t| (t, c.size)));

    let stride = GRID_CELL_SIDE + GRID_CELL_GAP;
    let total_w = cols as f32 * stride;
    let total_h = rows as f32 * stride;

    egui::ScrollArea::both()
        .id_salt("sprite_clip_sheet_grid")
        .max_height(PREVIEW_SIDE + 24.0)
        .auto_shrink([false, true])
        .show_viewport(ui, |ui, viewport| {
            let (grid_rect, _) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::hover());
            let first_col = ((viewport.min.x / stride).floor().max(0.0) as u32).min(cols);
            let last_col = ((viewport.max.x / stride).ceil().max(0.0) as u32).min(cols);
            let first_row = ((viewport.min.y / stride).floor().max(0.0) as u32).min(rows);
            let last_row = ((viewport.max.y / stride).ceil().max(0.0) as u32).min(rows);

            let painter = ui.painter_at(grid_rect);
            let mut drawn = 0usize;

            for r in first_row..last_row {
                for c in first_col..last_col {
                    drawn += 1;
                    let cell_min = grid_rect.min + Vec2::new(c as f32 * stride, r as f32 * stride);
                    let cell_rect = Rect::from_min_size(cell_min, Vec2::splat(GRID_CELL_SIDE));
                    let cell_id = ui.id().with(("sheet_cell", c, r));
                    let resp = ui.interact(cell_rect, cell_id, Sense::click());

                    paint_cell_preview(&painter, cell_rect, clip, c, r, tex, tokens);

                    let is_active = active_cell == Some((c, r));
                    let is_cursor = state.grid_cursor == (c, r);
                    let stroke = if is_active || resp.has_focus() {
                        Stroke::new(2.0, tokens.signal)
                    } else if resp.hovered() || is_cursor {
                        Stroke::new(1.5, tokens.widgets.hover_line)
                    } else {
                        Stroke::new(1.0, tokens.line)
                    };
                    painter.rect_stroke(cell_rect, 2.0, stroke, StrokeKind::Inside);

                    let spoken = tr!(
                        "ed-sprite-clip-editor-grid-cell",
                        "Add sheet cell column { $col }, row { $row }",
                        col = c,
                        row = r
                    );
                    let resp = a11y_audit::name(resp, egui::WidgetType::Button, &spoken);

                    if resp.clicked() {
                        state.grid_cursor = (c, r);
                        actions.push(PanelAction::Edit(vec![ClipChange::Insert(
                            None,
                            vec![ClipFrame::new(c, r, state.new_frame_duration_ms.max(1))],
                        )]));
                    }
                    if resp.has_focus() {
                        state.grid_cursor = (c, r);
                    }
                }
            }
            state.drawn_grid_cells = drawn;
        });
}

fn draw_frame_strip(
    ui: &mut egui::Ui,
    doc: &ClipDoc,
    preview_frame: Option<usize>,
    state: &mut SpriteClipPanelState,
    tokens: &ThemeTokens,
    actions: &mut Vec<PanelAction>,
) {
    let clip = &doc.clip;
    let count = clip.frames.len();
    let sel = state.selected_frame;

    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!(
            "ed-sprite-clip-editor-strip-title",
            "Frames ({ $count })",
            count = count
        ));

        let can_left = sel.is_some_and(|i| i > 0);
        let can_right = sel.is_some_and(|i| i + 1 < count);
        let can_remove = sel.is_some_and(|i| i < count);

        let left_label = tr!("ed-sprite-clip-editor-move-left", "Move frame left");
        if ui
            .add_enabled_ui(can_left, |ui| a11y_audit::glyph_button(ui, "<", &left_label))
            .inner
            .clicked()
            && let Some(i) = sel
            && i > 0
        {
            state.selected_frame = Some(i - 1);
            actions.push(PanelAction::Edit(vec![ClipChange::Move(i, i - 1)]));
        }

        let right_label = tr!("ed-sprite-clip-editor-move-right", "Move frame right");
        if ui
            .add_enabled_ui(can_right, |ui| a11y_audit::glyph_button(ui, ">", &right_label))
            .inner
            .clicked()
            && let Some(i) = sel
            && i + 1 < count
        {
            state.selected_frame = Some(i + 1);
            actions.push(PanelAction::Edit(vec![ClipChange::Move(i, i + 1)]));
        }

        if ui
            .add_enabled(
                can_remove,
                egui::Button::new(tr!("ed-sprite-clip-editor-remove", "Remove")).small(),
            )
            .clicked()
            && let Some(i) = sel
        {
            actions.push(PanelAction::Edit(vec![ClipChange::Remove(i, 1)]));
        }

        if let Some(i) = sel
            && let Some(frame) = clip.frames.get(i)
        {
            let dur_label = tr!("ed-sprite-clip-editor-frame-duration", "Duration (ms)");
            ui.label(&dur_label);
            let mut ms = frame.duration_ms;
            let r_ms = ui.add(egui::DragValue::new(&mut ms).range(1..=MAX_FRAME_DURATION_MS));
            a11y_audit::named_drag_value(r_ms, &dur_label, f64::from(ms));
            if ms != frame.duration_ms {
                actions.push(PanelAction::Edit(vec![ClipChange::Duration(i, ms)]));
            }
        }

        if count > 0 {
            let all_label = tr!("ed-sprite-clip-editor-all-ms", "All ms");
            ui.label(&all_label);
            let r_all =
                ui.add(egui::DragValue::new(&mut state.all_duration_ms).range(1..=MAX_FRAME_DURATION_MS));
            a11y_audit::named_drag_value(r_all, &all_label, f64::from(state.all_duration_ms));
            if ui
                .add(crate::controls::floor_button(
                    ui,
                    tr!("ed-sprite-clip-editor-apply-all", "Set all"),
                ))
                .clicked()
            {
                actions.push(PanelAction::Edit(vec![ClipChange::AllDurations(
                    state.all_duration_ms.max(1),
                )]));
            }
        }
    });

    if count == 0 {
        ui.weak(tr!(
            "ed-sprite-clip-editor-strip-empty",
            "Click cells in the sheet grid or use Add row to build the animation."
        ));
        return;
    }

    let tex = state
        .sheet_cache
        .as_ref()
        .and_then(|c| c.texture.as_ref().map(|t| (t, c.size)));
    let stride = STRIP_CHIP_WIDTH + STRIP_CHIP_GAP;
    let total_width = (count as f32 * stride).max(STRIP_CHIP_WIDTH);
    let mut any_focused = false;
    let mut drop_target: Option<usize> = None;

    egui::ScrollArea::horizontal()
        .id_salt("sprite_clip_frame_strip")
        .auto_shrink([false, true])
        .scroll_source(egui::scroll_area::ScrollSource {
            drag: egui::scroll_area::DragScroll::Never,
            ..Default::default()
        })
        .show_viewport(ui, |ui, viewport| {
            let (strip_rect, _) =
                ui.allocate_exact_size(Vec2::new(total_width, STRIP_CHIP_HEIGHT + 6.0), Sense::hover());
            let first = ((viewport.min.x / stride).floor().max(0.0) as usize).min(count);
            let last = (((viewport.max.x / stride).ceil().max(0.0) as usize) + 1).min(count);
            let painter = ui.painter_at(strip_rect);
            state.drawn_strip_frames = last.saturating_sub(first);

            for i in first..last {
                let frame = clip.frames[i];
                let chip_min = strip_rect.min + Vec2::new(i as f32 * stride, 2.0);
                let chip_rect = Rect::from_min_size(chip_min, Vec2::new(STRIP_CHIP_WIDTH, STRIP_CHIP_HEIGHT));
                let chip_id = ui.id().with(("strip_chip", i));
                let resp = ui.interact(chip_rect, chip_id, Sense::click_and_drag());

                let is_selected = state.selected_frame == Some(i);
                let is_playing_here = preview_frame == Some(i);
                let bg = if is_selected {
                    tokens.signal
                } else if resp.hovered() {
                    tokens.widgets.hover
                } else {
                    tokens.widgets.idle
                };
                let fg = if is_selected {
                    tokens.on_signal
                } else {
                    tokens.text
                };

                painter.rect_filled(chip_rect, 4.0, bg);
                let stroke = if is_playing_here || resp.has_focus() {
                    Stroke::new(2.0, tokens.signal)
                } else {
                    Stroke::new(1.0, tokens.line)
                };
                painter.rect_stroke(chip_rect, 4.0, stroke, StrokeKind::Inside);

                let thumb_rect = Rect::from_min_size(
                    chip_rect.min + Vec2::new(6.0, 5.0),
                    Vec2::new(STRIP_CHIP_WIDTH - 12.0, 38.0),
                );
                paint_cell_preview(&painter, thumb_rect, clip, frame.column, frame.row, tex, tokens);

                painter.text(
                    Pos2::new(chip_rect.center().x, chip_rect.min.y + 52.0),
                    egui::Align2::CENTER_CENTER,
                    format!("#{} ({},{})", i + 1, frame.column, frame.row),
                    egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
                    fg,
                );
                painter.text(
                    Pos2::new(chip_rect.center().x, chip_rect.min.y + 66.0),
                    egui::Align2::CENTER_CENTER,
                    format!("{} ms", frame.duration_ms),
                    egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
                    fg,
                );

                let spoken = tr!(
                    "ed-sprite-clip-editor-frame-chip",
                    "Frame { $index }, cell { $col }, { $row }, { $ms } milliseconds",
                    index = i + 1,
                    col = frame.column,
                    row = frame.row,
                    ms = frame.duration_ms
                );
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        is_selected,
                        spoken.clone(),
                    )
                });
                let resp = resp.on_hover_text(spoken);

                if resp.has_focus() {
                    any_focused = true;
                }
                if resp.clicked() {
                    state.selected_frame = Some(i);
                    actions.push(PanelAction::Seek {
                        time_ms: None,
                        frame: Some(i),
                        step: None,
                    });
                }
                if resp.drag_started() {
                    state.reorder_drag = Some(i);
                    state.selected_frame = Some(i);
                }
                if state.reorder_drag.is_some()
                    && let Some(ptr) = ui.ctx().pointer_latest_pos()
                    && chip_rect.contains(ptr)
                {
                    drop_target = Some(i);
                }
            }

            // Complete drag-to-reorder on pointer release.
            if let Some(from) = state.reorder_drag
                && !ui.input(|i| i.pointer.primary_down())
            {
                if let Some(to) = drop_target
                    && from != to
                    && to < count
                {
                    state.selected_frame = Some(to);
                    actions.push(PanelAction::Edit(vec![ClipChange::Move(from, to)]));
                }
                state.reorder_drag = None;
            }
        });

    state.strip_focused = any_focused;
}

fn draw_timeline(
    ui: &mut egui::Ui,
    doc: &ClipDoc,
    preview: &ClipPreview,
    preview_frame: Option<usize>,
    state: &mut SpriteClipPanelState,
    tokens: &ThemeTokens,
    actions: &mut Vec<PanelAction>,
) {
    let clip = &doc.clip;
    let (starts_ms, total_ms) = cumulative_starts_ms(clip);

    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!("ed-sprite-clip-editor-timeline", "Timeline"));
        ui.weak(tr!(
            "ed-sprite-clip-editor-timeline-total",
            "Total { $ms } ms",
            ms = total_ms
        ));
        let zoom_label = tr!("ed-sprite-clip-editor-timeline-zoom", "Timeline zoom");
        ui.label(&zoom_label);
        let r_zoom = ui.add(
            egui::DragValue::new(&mut state.timeline_zoom)
                .range(MIN_TIMELINE_ZOOM..=MAX_TIMELINE_ZOOM)
                .speed(2.0),
        );
        a11y_audit::named_drag_value(r_zoom, &zoom_label, f64::from(state.timeline_zoom));
    });

    if clip.frames.is_empty() || total_ms == 0 {
        return;
    }

    let px_per_ms = state.timeline_zoom / 100.0;
    let total_width = (total_ms as f32 * px_per_ms).max(TIMELINE_MIN_BLOCK_WIDTH);

    egui::ScrollArea::horizontal()
        .id_salt("sprite_clip_timeline")
        .auto_shrink([false, true])
        .scroll_source(egui::scroll_area::ScrollSource {
            drag: egui::scroll_area::DragScroll::Never,
            ..Default::default()
        })
        .show_viewport(ui, |ui, viewport| {
            let (track_rect, _) = ui.allocate_exact_size(
                Vec2::new(total_width + 16.0, TIMELINE_TRACK_HEIGHT + 8.0),
                Sense::hover(),
            );
            let painter = ui.painter_at(track_rect);
            painter.rect_filled(track_rect, 2.0, tokens.well);

            // Binary-search visible time window for O(visible) drawing on long clips.
            let vis_start_ms = ((viewport.min.x / px_per_ms).floor().max(0.0)) as u64;
            let vis_end_ms = ((viewport.max.x / px_per_ms).ceil().max(0.0)) as u64;
            let first = starts_ms
                .partition_point(|&s| s <= vis_start_ms)
                .saturating_sub(1);
            let last = starts_ms
                .partition_point(|&s| s <= vis_end_ms)
                .min(clip.frames.len());
            state.drawn_timeline_frames = last.saturating_sub(first);

            for (i, &start_ms) in starts_ms.iter().enumerate().take(last).skip(first) {
                let frame = clip.frames[i];
                let x0 = track_rect.min.x + start_ms as f32 * px_per_ms;
                let w = (frame.duration_ms as f32 * px_per_ms).max(TIMELINE_MIN_BLOCK_WIDTH);
                let block_rect = Rect::from_min_size(
                    Pos2::new(x0, track_rect.min.y + 4.0),
                    Vec2::new(w, TIMELINE_TRACK_HEIGHT),
                );

                let handle_w = TIMELINE_HANDLE_WIDTH.min(w * 0.4);
                let body_rect = Rect::from_min_max(
                    block_rect.min,
                    Pos2::new(
                        (block_rect.max.x - handle_w).max(block_rect.min.x + 1.0),
                        block_rect.max.y,
                    ),
                );
                let handle_rect = Rect::from_min_max(
                    Pos2::new(block_rect.max.x - handle_w, block_rect.min.y),
                    block_rect.max,
                );

                let body_resp = ui.interact(body_rect, ui.id().with(("timeline_block", i)), Sense::click());
                let handle_resp =
                    ui.interact(handle_rect, ui.id().with(("timeline_retime", i)), Sense::drag());

                let is_selected = state.selected_frame == Some(i);
                let is_active = preview_frame == Some(i);
                let fill = if is_selected {
                    tokens.signal
                } else if is_active {
                    tokens.widgets.hover
                } else {
                    tokens.widgets.idle
                };
                let fg = if is_selected {
                    tokens.on_signal
                } else {
                    tokens.text
                };

                painter.rect_filled(block_rect, 3.0, fill);
                painter.rect_stroke(block_rect, 3.0, Stroke::new(1.0, tokens.line), StrokeKind::Inside);
                // Visual drag grip along the right edge.
                painter.line_segment(
                    [
                        Pos2::new(block_rect.max.x - 3.0, block_rect.min.y + 8.0),
                        Pos2::new(block_rect.max.x - 3.0, block_rect.max.y - 8.0),
                    ],
                    Stroke::new(1.5, fg),
                );

                if w >= 36.0 {
                    painter.text(
                        body_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        format!("#{} {}ms", i + 1, frame.duration_ms),
                        egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
                        fg,
                    );
                }

                let block_spoken = tr!(
                    "ed-sprite-clip-editor-timeline-block",
                    "Timeline frame { $index }, { $ms } milliseconds",
                    index = i + 1,
                    ms = frame.duration_ms
                );
                body_resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        is_selected,
                        block_spoken.clone(),
                    )
                });
                let body_resp = body_resp.on_hover_text(block_spoken);

                let handle_spoken = tr!(
                    "ed-sprite-clip-editor-timeline-handle",
                    "Drag to retime frame { $index }",
                    index = i + 1
                );
                let handle_resp = a11y_audit::name(handle_resp, egui::WidgetType::Slider, &handle_spoken);

                if body_resp.has_focus() {
                    state.strip_focused = true;
                }
                if body_resp.clicked() {
                    state.selected_frame = Some(i);
                    actions.push(PanelAction::Seek {
                        time_ms: None,
                        frame: Some(i),
                        step: None,
                    });
                }

                if (handle_resp.drag_started() || (handle_resp.dragged() && state.retime_drag.is_none()))
                    && let Some(pos) = handle_resp
                        .interact_pointer_pos()
                        .or_else(|| ui.ctx().pointer_latest_pos())
                {
                    state.retime_drag = Some((i, frame.duration_ms, pos.x));
                    state.selected_frame = Some(i);
                }
                if handle_resp.dragged()
                    && let Some((drag_idx, start_ms, start_x)) = state.retime_drag
                    && drag_idx == i
                    && let Some(pos) = handle_resp
                        .interact_pointer_pos()
                        .or_else(|| ui.ctx().pointer_latest_pos())
                {
                    let delta_ms = ((pos.x - start_x) / px_per_ms).round() as i64;
                    let target =
                        (i64::from(start_ms) + delta_ms).clamp(1, i64::from(MAX_FRAME_DURATION_MS)) as u32;
                    if target != frame.duration_ms {
                        actions.push(PanelAction::Edit(vec![ClipChange::Duration(i, target)]));
                    }
                }
                if handle_resp.drag_stopped() {
                    state.retime_drag = None;
                }
            }

            // Playhead line at current preview time.
            let head_x = track_rect.min.x + preview.time_ms as f32 * px_per_ms;
            painter.line_segment(
                [
                    Pos2::new(head_x, track_rect.min.y),
                    Pos2::new(head_x, track_rect.max.y),
                ],
                Stroke::new(2.0, tokens.warn),
            );
        });
}

/// Processes keyboard shortcuts for the Sprite Clip panel once per frame when no text field is
/// active.
fn handle_panel_keys(
    ui: &mut egui::Ui,
    doc: &ClipDoc,
    preview: &ClipPreview,
    state: &mut SpriteClipPanelState,
    actions: &mut Vec<PanelAction>,
) {
    if !ui.rect_contains_pointer(ui.max_rect()) && !state.strip_focused {
        return;
    }
    if ui.ctx().egui_wants_keyboard_input() && !state.strip_focused {
        return;
    }
    let key_guard_id = ui.id().with("sprite_clip_keys");
    if !canvas_keys::first_in_this_frame(ui, key_guard_id) {
        return;
    }
    let clip = &doc.clip;
    let count = clip.frames.len();

    let (space, home, end, left, right, plus, minus, delete, shift) = ui.input(|i| {
        let event_shift = i.events.iter().any(|ev| {
            matches!(
                ev,
                egui::Event::Key {
                    pressed: true,
                    modifiers,
                    ..
                } if modifiers.shift
            )
        });
        (
            i.key_pressed(egui::Key::Space),
            i.key_pressed(egui::Key::Home),
            i.key_pressed(egui::Key::End),
            i.key_pressed(egui::Key::ArrowLeft),
            i.key_pressed(egui::Key::ArrowRight),
            i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals),
            i.key_pressed(egui::Key::Minus),
            i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
            i.modifiers.shift || event_shift,
        )
    });

    if space && count > 0 {
        actions.push(PanelAction::SetPlaying(!preview.playing));
        return;
    }
    if home && count > 0 {
        state.selected_frame = Some(0);
        actions.push(PanelAction::Seek {
            time_ms: None,
            frame: Some(0),
            step: None,
        });
        return;
    }
    if end && count > 0 {
        let last = count - 1;
        state.selected_frame = Some(last);
        actions.push(PanelAction::Seek {
            time_ms: None,
            frame: Some(last),
            step: None,
        });
        return;
    }
    if count == 0 {
        return;
    }

    let current = state.selected_frame.unwrap_or(0).min(count - 1);

    if left {
        if shift && current > 0 {
            let target = current - 1;
            state.selected_frame = Some(target);
            actions.push(PanelAction::Edit(vec![ClipChange::Move(current, target)]));
        } else if !shift {
            let target = current.saturating_sub(1);
            state.selected_frame = Some(target);
            actions.push(PanelAction::Seek {
                time_ms: None,
                frame: Some(target),
                step: None,
            });
        }
        return;
    }
    if right {
        if shift && current + 1 < count {
            let target = current + 1;
            state.selected_frame = Some(target);
            actions.push(PanelAction::Edit(vec![ClipChange::Move(current, target)]));
        } else if !shift {
            let target = (current + 1).min(count - 1);
            state.selected_frame = Some(target);
            actions.push(PanelAction::Seek {
                time_ms: None,
                frame: Some(target),
                step: None,
            });
        }
        return;
    }

    let step = if shift {
        DURATION_KEY_COARSE_MS
    } else {
        DURATION_KEY_STEP_MS
    };
    if plus {
        let cur_ms = clip.frames[current].duration_ms;
        let next_ms = cur_ms.saturating_add(step).min(MAX_FRAME_DURATION_MS);
        if next_ms != cur_ms {
            actions.push(PanelAction::Edit(vec![ClipChange::Duration(current, next_ms)]));
        }
        return;
    }
    if minus {
        let cur_ms = clip.frames[current].duration_ms;
        let next_ms = cur_ms.saturating_sub(step).max(1);
        if next_ms != cur_ms {
            actions.push(PanelAction::Edit(vec![ClipChange::Duration(current, next_ms)]));
        }
        return;
    }
    if delete {
        actions.push(PanelAction::Edit(vec![ClipChange::Remove(current, 1)]));
    }
}

fn apply_actions(world: &mut World, state: &mut SpriteClipPanelState, actions: Vec<PanelAction>) {
    for action in actions {
        let result: Result<Option<String>, String> = match action {
            PanelAction::Open(path) => open_clip(world, &path)
                .map(|()| {
                    Some(tr!(
                        "ed-sprite-clip-editor-opened",
                        "Opened { $path }",
                        path = path
                    ))
                })
                .map_err(|e| e.message),
            PanelAction::New(path) => new_clip(world, &path, SpriteClip::default())
                .map(|()| {
                    Some(tr!(
                        "ed-sprite-clip-editor-created",
                        "Started { $path }",
                        path = path
                    ))
                })
                .map_err(|e| e.message),
            PanelAction::Save => save_clip(world)
                .map(|bytes| {
                    Some(if bytes == 0 {
                        tr!("ed-sprite-clip-editor-no-changes", "No unsaved changes")
                    } else {
                        tr!("ed-sprite-clip-editor-saved", "Saved sprite clip")
                    })
                })
                .map_err(|e| e.message),
            PanelAction::Edit(changes) => edit_clip(world, &changes).map(|_| None).map_err(|e| e.message),
            PanelAction::Seek { time_ms, frame, step } => seek_preview(world, time_ms, frame, step)
                .map(|shown| {
                    state.selected_frame = Some(shown);
                    None
                })
                .map_err(|e| e.message),
            PanelAction::SetPlaying(playing) => {
                set_preview_playing(world, playing);
                Ok(None)
            }
            PanelAction::AssignSelected => {
                let entity = world.get_resource::<Selection>().and_then(Selection::primary);
                match entity {
                    Some(e) => assign_clip(world, e)
                        .map(|()| {
                            Some(tr!(
                                "ed-sprite-clip-editor-assigned",
                                "Assigned clip to selected entity"
                            ))
                        })
                        .map_err(|err| err.message),
                    None => Err(tr!(
                        "ed-sprite-clip-editor-no-selection",
                        "Select a Sprite entity before assigning"
                    )),
                }
            }
            PanelAction::ReloadSheet => {
                state.sheet_cache = None;
                Ok(None)
            }
        };
        match result {
            Ok(Some(msg)) => {
                state.status = Some(msg);
                state.error = None;
            }
            Ok(None) => {
                state.error = None;
            }
            Err(err) => {
                state.error = Some(err);
            }
        }
    }
}
