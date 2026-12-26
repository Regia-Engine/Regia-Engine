// SPDX-License-Identifier: MPL-2.0
//! The layer stack section of the material graph editor's details column (MAT-10,
//! `docs/specs/80-matgraph-remainder.md` § 14 item 8, ADR-15152).
//!
//! The section lists a material's stack entries top to bottom (the top entry wins), each with a
//! visibility toggle, its name, a drag handle, Up and Down buttons and a Remove button; the base
//! entry 0 stays at the bottom, always visible. Selecting an entry opens its fields (name, layer
//! asset, blend, mask node, weight) and its parameter and texture overrides, and offers the
//! preview's solo and mask modes. On an instance tab the section edits the instance's per-entry
//! overrides (`layer_<slot>__<param>`) and resets them to the parent per entry or for the whole
//! stack; structural edits stay on the parent graph.
//!
//! Every document change is a [`PendingEdit`], applied through `super::edit` as one command on
//! the editor's global undo stack (slider drags coalesce by key). Selection, preview mode and the
//! text drafts are view state and never touch the stack. The composed stack the section reads is
//! cached per document revision, so a frame that changes nothing composes nothing.

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_matgraph::{
    LayerComposeOptions, LayerPreviewMode, MAX_MATERIAL_LAYERS, MaterialGraph, MaterialInstance,
    MaterialLayerSlot, MissingLayerPolicy, ParamDecl, ParamValue,
};

use regia_render::RenderDevice;

use super::layer_stack::{
    LayerSlotPatch, compose_editor_layers, stack_add, stack_move, stack_remove, stack_set,
};
use super::{Diagnostics, DocMode, MatGraphEditor, PendingEdit, PreviewSource};

/// The thumbnails the preview thread rendered: per entry index, its image or why it has none.
type ThumbRenders = Vec<(usize, Result<egui::ColorImage, String>)>;

/// Drag payload of a stack row: the entry's bottom-to-top index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerDrag(pub usize);

/// One parameter a layer declares, as the section lists it.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerParamRow {
    /// The name the layer asset declares.
    pub param: String,
    /// The composed material's name for it (`layer_<slot>__<param>`), which instances override.
    pub scoped: String,
    /// The composed declaration: its value is the entry's override, else the layer's default.
    pub decl: ParamDecl,
}

/// One texture a layer declares.
#[derive(Clone, Debug, PartialEq)]
pub struct LayerTextureRow {
    /// The name the layer asset declares.
    pub texture: String,
    /// The composed material's name for it (`layer_<slot>__<texture>`).
    pub scoped: String,
    /// The composed image path: the entry's override, else the layer's default.
    pub path: String,
}

/// What the section knows about one stack entry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LayerEntryView {
    /// The layer asset could not be read; the stack skips the entry.
    pub missing: bool,
    /// The layer's parameters, in declaration order.
    pub params: Vec<LayerParamRow>,
    /// The layer's textures, in declaration order.
    pub textures: Vec<LayerTextureRow>,
}

/// The composed stack the section reads for one document revision.
#[derive(Clone, Debug, Default)]
pub struct LayerStackView {
    /// Per entry, bottom to top (empty entries when the stack does not compose).
    pub entries: Vec<LayerEntryView>,
    /// Texture bindings the composed material uses.
    pub texture_bindings: usize,
    /// The binding limit.
    pub texture_binding_limit: usize,
    /// Composition errors (the preview falls back to the base entry).
    pub errors: Vec<String>,
    /// Composition warnings (skipped missing entries).
    pub warnings: Vec<String>,
    /// The composed material, which validates instance overrides of layer parameters.
    pub composed: Option<Arc<MaterialGraph>>,
}

/// The section's view state (not part of the document; never undone).
#[derive(Default)]
pub struct LayerPanelState {
    /// The selected entry (bottom-to-top index).
    pub selected: Option<usize>,
    /// What the preview shows: the whole stack, one entry alone, or one entry's mask.
    pub preview: LayerPreviewMode,
    /// The layer asset path typed into the Add row.
    pub add_layer: String,
    /// The last edit compiled a new shader permutation (its compiled key changed).
    pub new_shader: bool,
    /// The (session, revision, key) the badge was last computed from.
    seen_key: Option<(u64, u64, Option<u64>)>,
    /// The cached composed stack and the (session, graph revision) it was built at.
    view: Option<((u64, u64), LayerStackView)>,
    /// Text being typed into an entry field, by (entry, field); committed on Enter or focus loss.
    drafts: BTreeMap<(usize, String), String>,
    /// The per-entry thumbnail renders on the preview thread.
    thumb_job: crate::preview_worker::AsyncPreview<ThumbRenders>,
    /// The uploaded thumbnails, per entry, and the key they were rendered for.
    thumbs: Option<(u64, Vec<Option<egui::TextureHandle>>)>,
}

impl LayerPanelState {
    /// The thumbnail of entry `index`, once the preview thread has rendered it.
    #[must_use]
    pub fn thumbnail(&self, index: usize) -> Option<egui::TextureId> {
        let (_, textures) = self.thumbs.as_ref()?;
        textures.get(index)?.as_ref().map(egui::TextureHandle::id)
    }

    /// The cached composed stack, if one was built.
    #[must_use]
    pub fn view(&self) -> Option<&LayerStackView> {
        self.view.as_ref().map(|(_, v)| v)
    }

    /// The preview mode with an index that still names an entry of a stack of `len` entries
    /// (`Full` otherwise), so a removed entry never leaves the preview pointing past the end.
    #[must_use]
    pub fn preview_for(&self, len: usize) -> LayerPreviewMode {
        match self.preview {
            LayerPreviewMode::Solo(i) | LayerPreviewMode::Mask(i) if i >= len => LayerPreviewMode::Full,
            mode => mode,
        }
    }
}

/// Where a row dropped onto another row moves: `Some((from, to))`, or `None` when the drop is
/// refused without a message (the base entry never moves and nothing lands on or below it) or
/// changes nothing.
#[must_use]
pub fn drop_move(from: usize, onto: usize, len: usize) -> Option<(usize, usize)> {
    if from == 0 || onto == 0 || from == onto || from >= len || onto >= len {
        return None;
    }
    Some((from, onto))
}

/// Where Add puts a new entry: above the selected entry, else on top. An empty stack gets its
/// base entry at 0.
#[must_use]
pub fn add_index(selected: Option<usize>, len: usize) -> Option<usize> {
    if len == 0 {
        return None;
    }
    Some(selected.map_or(len, |s| (s + 1).min(len)))
}

/// Builds the section's view of `editor`'s stack: every entry's parameter and texture rows from
/// the composed material, the binding count, and the diagnostics.
#[must_use]
pub fn build_view(editor: &MatGraphEditor) -> LayerStackView {
    let graph = &editor.doc.graph;
    let mut view = LayerStackView {
        entries: vec![LayerEntryView::default(); graph.layers.len()],
        texture_binding_limit: regia_render::surface_graph::GRAPH_TEXTURE_SLOTS,
        ..LayerStackView::default()
    };
    if graph.layers.is_empty() {
        return view;
    }
    let live = editor.live_functions();
    let dir = editor.graph_dir();
    let options = LayerComposeOptions {
        preview: LayerPreviewMode::Full,
        missing_policy: MissingLayerPolicy::SkipUpperWithWarning,
    };
    match compose_editor_layers(graph, dir.as_deref(), editor.root.as_deref(), &live, &options) {
        Ok(composed) => {
            let report = composed.report;
            view.texture_bindings = report.texture_bindings;
            view.texture_binding_limit = report.texture_binding_limit;
            view.warnings = report.warnings;
            for (entry, resolved) in view.entries.iter_mut().zip(&report.entries) {
                entry.missing = resolved.missing;
                entry.params = resolved
                    .param_names
                    .iter()
                    .filter_map(|(param, scoped)| {
                        let decl = composed.graph.params.iter().find(|p| p.name == *scoped)?;
                        Some(LayerParamRow {
                            param: param.clone(),
                            scoped: scoped.clone(),
                            decl: decl.clone(),
                        })
                    })
                    .collect();
                entry.textures = resolved
                    .texture_names
                    .iter()
                    .filter_map(|(texture, scoped)| {
                        let decl = composed.graph.textures.iter().find(|t| t.name == *scoped)?;
                        Some(LayerTextureRow {
                            texture: texture.clone(),
                            scoped: scoped.clone(),
                            path: decl.path.clone(),
                        })
                    })
                    .collect();
            }
            view.composed = Some(Arc::new(composed.graph));
        }
        Err(errors) => view.errors = errors.iter().map(ToString::to_string).collect(),
    }
    view
}

/// Rebuilds the cached view when the document changed since it was built, and recomputes the
/// new-shader badge when the revision moved.
pub fn refresh(editor: &mut MatGraphEditor, diag: &Diagnostics) {
    let key = (editor.session, editor.graph_revision());
    if editor
        .ui
        .layers
        .view
        .as_ref()
        .is_none_or(|(have, _)| *have != key)
    {
        let view = build_view(editor);
        editor.ui.layers.view = Some((key, view));
    }
    let seen = (editor.session, editor.revision, diag.key);
    let state = &mut editor.ui.layers;
    match state.seen_key {
        Some((session, revision, _)) if session == seen.0 && revision == seen.1 => {}
        Some((session, _, before)) if session == seen.0 => {
            state.new_shader = before.is_some() && seen.2.is_some() && before != seen.2;
            state.seen_key = Some(seen);
        }
        _ => {
            state.new_shader = false;
            state.seen_key = Some(seen);
        }
    }
    let len = editor.doc.graph.layers.len();
    let state = &mut editor.ui.layers;
    if state.selected.is_some_and(|s| s >= len) {
        state.selected = len.checked_sub(1);
    }
    state.preview = state.preview_for(len);
}

/// The edge of a row thumbnail in points: one and a half control heights, so it follows the theme's
/// spacing and the editor's UI scale.
fn thumb_side(ui: &egui::Ui) -> f32 {
    ui.spacing().interact_size.y * 1.5
}

/// Uploads finished thumbnails and asks the preview thread for new ones when the document changed:
/// each entry's own surface (its solo preview) on the preview sphere. The sources are composed here
/// once per revision; the renders run on the preview thread.
fn thumbnails(ui: &egui::Ui, editor: &mut MatGraphEditor, device: &RenderDevice) {
    let count = editor.doc.graph.layers.len();
    let key = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        (editor.session, editor.graph_revision(), count).hash(&mut h);
        h.finish()
    };
    if let Some((have, rendered)) = editor.ui.layers.thumb_job.take() {
        let textures = (0..count)
            .map(|i| {
                let image = rendered.iter().find(|(j, _)| *j == i)?.1.as_ref().ok()?;
                Some(ui.ctx().load_texture(
                    format!("regia-matgraph-layer-thumb-{i}"),
                    image.clone(),
                    egui::TextureOptions::LINEAR,
                ))
            })
            .collect();
        editor.ui.layers.thumbs = Some((have, textures));
    }
    let fresh = editor
        .ui
        .layers
        .thumbs
        .as_ref()
        .is_some_and(|(have, _)| *have == key);
    if count == 0 || fresh || editor.ui.layers.thumb_job.requested() == Some(key) {
        return;
    }
    let _span = tracing::info_span!(target: "regia_editor", "matgraph_layer_thumbnails").entered();
    let sources: Vec<(usize, Result<PreviewSource, String>)> = (0..count)
        .map(|i| (i, editor.preview_source_for_layer(LayerPreviewMode::Solo(i))))
        .collect();
    let root = editor.root.clone();
    let device = device.clone();
    let px = (thumb_side(ui) * ui.ctx().pixels_per_point()).round().max(16.0);
    editor.ui.layers.thumb_job.request(key, Some(ui.ctx()), move || {
        sources
            .into_iter()
            .map(|(i, source)| {
                let image = source.and_then(|s| {
                    super::preview::render_graph_preview(
                        &device,
                        &s.graph,
                        s.dir.as_deref(),
                        root.as_deref(),
                        [px, px],
                    )
                });
                (i, image)
            })
            .collect()
    });
}

/// The layer stack section: drawn for material graphs and for instances of stacked materials.
/// `device` renders the row thumbnails (none without one).
pub fn layer_stack_ui(
    ui: &mut egui::Ui,
    editor: &mut MatGraphEditor,
    device: Option<&RenderDevice>,
    diag: &Diagnostics,
    pending: &mut Vec<PendingEdit>,
) {
    let _span = tracing::info_span!(target: "regia_editor", "matgraph_layer_stack_panel").entered();
    let instance = match &editor.doc.mode {
        DocMode::Graph => None,
        DocMode::Instance(instance) => Some(instance.clone()),
        DocMode::Function(_) => return,
    };
    if instance.is_some() && editor.doc.graph.layers.is_empty() {
        return;
    }
    refresh(editor, diag);
    if let Some(device) = device {
        thumbnails(ui, editor, device);
    }
    let layers = editor.doc.graph.layers.clone();
    let state = &mut editor.ui.layers;
    let view = state.view().cloned().unwrap_or_default();
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    let count = layers.len();
    egui::CollapsingHeader::new(tr!(
        "ed-matgraph-editor-layer-stack-heading",
        "Layer stack ({ $count } of { $max })",
        count = count,
        max = MAX_MATERIAL_LAYERS
    ))
    .id_salt("matgraph-layer-stack")
    .default_open(true)
    .show(ui, |ui| {
        if state.new_shader {
            let _ = ui
                .colored_label(
                    accents.log_warn,
                    tr!("ed-matgraph-editor-layer-new-shader", "New shader"),
                )
                .on_hover_text(tr!(
                    "ed-matgraph-editor-layer-new-shader-hint",
                    "The last change compiles a new shader permutation."
                ));
        }
        if count > 0 {
            ui.weak(tr!(
                "ed-matgraph-editor-layer-bindings",
                "Texture bindings: { $used } of { $limit }",
                used = view.texture_bindings,
                limit = view.texture_binding_limit
            ));
        }
        for error in &view.errors {
            ui.colored_label(accents.error_text, error);
        }
        for warning in &view.warnings {
            ui.colored_label(accents.log_warn, warning);
        }
        if count == 0 {
            ui.weak(tr!(
                "ed-matgraph-editor-layer-empty",
                "No layers. Add a base layer to build this material from layer assets."
            ));
        }
        // Top to bottom: the entry drawn first wins where layers overlap.
        for index in (0..count).rev() {
            entry_row_ui(ui, state, &layers, index, &view, instance.is_some(), pending);
        }
        match &instance {
            None => add_row_ui(ui, state, count, pending),
            Some(instance) => reset_stack_ui(ui, instance, &view, pending),
        }
        if let Some(selected) = state.selected.filter(|s| *s < count) {
            ui.separator();
            preview_mode_ui(ui, state, &layers[selected], selected);
            match &instance {
                None => entry_fields_ui(ui, state, &layers[selected], selected, pending),
                Some(instance) => {
                    instance_entry_ui(ui, instance, &layers[selected], selected, &view, pending);
                }
            }
            if instance.is_none() {
                entry_overrides_ui(ui, state, &layers[selected], selected, &view, pending);
            }
        }
    });
}

/// One stack row: drag handle, visibility, the selectable name, Up, Down and Remove.
fn entry_row_ui(
    ui: &mut egui::Ui,
    state: &mut LayerPanelState,
    layers: &[MaterialLayerSlot],
    index: usize,
    view: &LayerStackView,
    on_instance: bool,
    pending: &mut Vec<PendingEdit>,
) {
    let accents = crate::theme::ui_tokens(ui.ctx()).accents;
    let slot = &layers[index];
    let count = layers.len();
    let name = slot.name.as_str();
    let structural = !on_instance;
    let drag_id = egui::Id::new(("matgraph-layer-row", index, name));
    let dropped = ui.dnd_drop_zone::<LayerDrag, _>(egui::Frame::new(), |ui| {
        ui.horizontal(|ui| {
            if structural && index > 0 {
                ui.dnd_drag_source(drag_id, LayerDrag(index), |ui| {
                    let _ = ui.label("⠿").on_hover_text(tr!(
                        "ed-matgraph-editor-layer-drag-hint",
                        "Drag onto another layer to reorder; the base layer stays at the bottom."
                    ));
                });
            }
            if let Some(texture) = state.thumbnail(index) {
                let side = thumb_side(ui);
                ui.add(egui::Image::new((texture, egui::vec2(side, side))));
            }
            let mut visible = slot.enabled;
            let check = ui.add_enabled_ui(structural && index > 0, |ui| {
                crate::a11y_audit::bare_checkbox(
                    ui,
                    &mut visible,
                    &tr!(
                        "ed-matgraph-editor-layer-visible",
                        "Show layer { $name }",
                        name = name
                    ),
                )
            });
            if check.inner.changed() {
                pending.push(PendingEdit::new(
                    tr!("ed-matgraph-editor-layer-undo-visibility", "layer visibility"),
                    None,
                    move |d| {
                        stack_set(
                            d,
                            index,
                            LayerSlotPatch {
                                enabled: Some(visible),
                                ..LayerSlotPatch::default()
                            },
                        )
                    },
                ));
            }
            let label = if index == 0 {
                tr!(
                    "ed-matgraph-editor-layer-base-name",
                    "{ $name } (base)",
                    name = name
                )
            } else {
                name.to_string()
            };
            let select = crate::a11y_audit::name(
                ui.selectable_label(state.selected == Some(index), label),
                egui::WidgetType::SelectableLabel,
                &tr!(
                    "ed-matgraph-editor-layer-select",
                    "Select layer { $name }",
                    name = name
                ),
            );
            if select.clicked() {
                state.selected = Some(index);
            }
            if view.entries.get(index).is_some_and(|e| e.missing) {
                ui.colored_label(
                    accents.log_warn,
                    tr!("ed-matgraph-editor-layer-missing", "missing layer"),
                );
            }
            if !slot.enabled {
                ui.weak(tr!("ed-matgraph-editor-layer-hidden", "hidden"));
            }
            if structural {
                let up = ui.add_enabled(
                    index > 0 && index + 1 < count,
                    egui::Button::new(tr!("ed-matgraph-editor-layer-up", "Up")).small(),
                );
                let up = crate::a11y_audit::name(
                    up,
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-matgraph-editor-layer-move-up",
                        "Move layer { $name } up",
                        name = name
                    ),
                );
                if up.clicked() {
                    pending.push(move_edit(index, index + 1));
                }
                let down = ui.add_enabled(
                    index > 1,
                    egui::Button::new(tr!("ed-matgraph-editor-layer-down", "Down")).small(),
                );
                let down = crate::a11y_audit::name(
                    down,
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-matgraph-editor-layer-move-down",
                        "Move layer { $name } down",
                        name = name
                    ),
                );
                if down.clicked() {
                    pending.push(move_edit(index, index - 1));
                }
                let removable = index > 0 || count == 1;
                let remove = ui
                    .add_enabled(
                        removable,
                        egui::Button::new(tr!("ed-matgraph-editor-layer-remove", "Remove")).small(),
                    )
                    .on_disabled_hover_text(tr!(
                        "ed-matgraph-editor-layer-remove-base-hint",
                        "The base layer stays while other layers are above it."
                    ));
                let remove = crate::a11y_audit::name(
                    remove,
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-matgraph-editor-layer-remove-named",
                        "Remove layer { $name }",
                        name = name
                    ),
                );
                if remove.clicked() {
                    if state.selected == Some(index) {
                        state.selected = None;
                    }
                    pending.push(PendingEdit::new(
                        tr!("ed-matgraph-editor-layer-undo-remove", "remove material layer"),
                        None,
                        move |d| stack_remove(d, index).map(|_| ()),
                    ));
                }
            }
        });
    });
    if structural
        && let Some(payload) = dropped.1
        && let Some((from, to)) = drop_move(payload.0, index, count)
    {
        pending.push(move_edit(from, to));
    }
}

fn move_edit(from: usize, to: usize) -> PendingEdit {
    PendingEdit::new(
        tr!("ed-matgraph-editor-layer-undo-reorder", "reorder material layer"),
        None,
        move |d| stack_move(d, from, to),
    )
}

/// The Add row: the layer asset path and the Add layer button (inserts above the selected entry;
/// disabled at the cap).
fn add_row_ui(ui: &mut egui::Ui, state: &mut LayerPanelState, count: usize, pending: &mut Vec<PendingEdit>) {
    ui.horizontal(|ui| {
        let field = ui.add(
            crate::controls::floor_singleline(ui, &mut state.add_layer).hint_text(tr!(
                "ed-matgraph-editor-layer-add-hint",
                "assets/…/name.matlayer.ron"
            )),
        );
        crate::a11y_audit::name(
            field,
            egui::WidgetType::TextEdit,
            &tr!("ed-matgraph-editor-layer-add-path", "New layer asset path"),
        );
        let full = count >= MAX_MATERIAL_LAYERS;
        let ready = !full && !state.add_layer.trim().is_empty();
        let add = ui
            .add_enabled(
                ready,
                egui::Button::new(tr!("ed-matgraph-editor-layer-add", "Add layer")),
            )
            .on_disabled_hover_text(if full {
                tr!(
                    "ed-matgraph-editor-layer-add-full",
                    "A stack holds at most { $max } layers.",
                    max = MAX_MATERIAL_LAYERS
                )
            } else {
                tr!(
                    "ed-matgraph-editor-layer-add-needs-path",
                    "Type the path of a layer asset first."
                )
            });
        if add.clicked() {
            let slot = MaterialLayerSlot::new("", state.add_layer.trim());
            let at = add_index(state.selected, count);
            state.selected = Some(at.unwrap_or(0));
            state.add_layer.clear();
            pending.push(PendingEdit::new(
                tr!("ed-matgraph-editor-layer-undo-add", "add material layer"),
                None,
                move |d| stack_add(d, slot, at).map(|_| ()),
            ));
        }
    });
}

/// Full stack, Solo and Show mask for the selected entry (view state read by the preview).
fn preview_mode_ui(ui: &mut egui::Ui, state: &mut LayerPanelState, slot: &MaterialLayerSlot, index: usize) {
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-matgraph-editor-layer-preview", "Preview"));
        let full = crate::a11y_audit::name(
            ui.selectable_label(
                state.preview == LayerPreviewMode::Full,
                tr!("ed-matgraph-editor-layer-preview-full", "Full stack"),
            ),
            egui::WidgetType::SelectableLabel,
            &tr!(
                "ed-matgraph-editor-layer-preview-full-named",
                "Preview the full stack"
            ),
        );
        if full.clicked() {
            state.preview = LayerPreviewMode::Full;
        }
        let solo_on = state.preview == LayerPreviewMode::Solo(index);
        let solo = crate::a11y_audit::name(
            ui.selectable_label(solo_on, tr!("ed-matgraph-editor-layer-solo", "Solo")),
            egui::WidgetType::SelectableLabel,
            &tr!(
                "ed-matgraph-editor-layer-solo-named",
                "Preview layer { $name } alone",
                name = slot.name
            ),
        );
        if solo.clicked() {
            state.preview = if solo_on {
                LayerPreviewMode::Full
            } else {
                LayerPreviewMode::Solo(index)
            };
        }
        if index > 0 {
            let mask_on = state.preview == LayerPreviewMode::Mask(index);
            let mask = crate::a11y_audit::name(
                ui.selectable_label(mask_on, tr!("ed-matgraph-editor-layer-mask", "Show mask")),
                egui::WidgetType::SelectableLabel,
                &tr!(
                    "ed-matgraph-editor-layer-mask-named",
                    "Preview the mask of layer { $name }",
                    name = slot.name
                ),
            );
            if mask.clicked() {
                state.preview = if mask_on {
                    LayerPreviewMode::Full
                } else {
                    LayerPreviewMode::Mask(index)
                };
            }
        }
    });
}

/// A text field holding a draft while focused; returns the text when the user commits a change
/// (Enter or focus loss).
fn draft_field(
    ui: &mut egui::Ui,
    drafts: &mut BTreeMap<(usize, String), String>,
    key: (usize, String),
    current: &str,
    spoken: &str,
) -> Option<String> {
    let mut text = drafts.get(&key).cloned().unwrap_or_else(|| current.to_string());
    let response = ui.add(crate::controls::floor_singleline(ui, &mut text));
    let response = crate::a11y_audit::name(response, egui::WidgetType::TextEdit, spoken);
    if response.lost_focus() {
        drafts.remove(&key);
        return (text != current).then_some(text);
    }
    if response.has_focus() || response.changed() {
        drafts.insert(key, text);
    }
    None
}

fn set_edit(index: usize, merge_key: Option<String>, patch: LayerSlotPatch) -> PendingEdit {
    PendingEdit::new(
        tr!("ed-matgraph-editor-layer-undo-edit", "edit material layer"),
        merge_key,
        move |d| stack_set(d, index, patch),
    )
}

/// The selected entry's fields: name, layer asset, blend, mask node and weight.
fn entry_fields_ui(
    ui: &mut egui::Ui,
    state: &mut LayerPanelState,
    slot: &MaterialLayerSlot,
    index: usize,
    pending: &mut Vec<PendingEdit>,
) {
    egui::Grid::new(("matgraph-layer-fields", index))
        .num_columns(2)
        .show(ui, |ui| {
            ui.label(tr!("ed-matgraph-editor-layer-field-name", "Name"));
            if let Some(name) = draft_field(
                ui,
                &mut state.drafts,
                (index, "name".to_string()),
                &slot.name,
                &tr!("ed-matgraph-editor-layer-field-name-named", "Layer entry name"),
            ) {
                pending.push(set_edit(
                    index,
                    None,
                    LayerSlotPatch {
                        name: Some(name),
                        ..LayerSlotPatch::default()
                    },
                ));
            }
            ui.end_row();
            ui.label(tr!("ed-matgraph-editor-layer-field-asset", "Layer asset"));
            if let Some(layer) = draft_field(
                ui,
                &mut state.drafts,
                (index, "layer".to_string()),
                &slot.layer,
                &tr!("ed-matgraph-editor-layer-field-asset-named", "Layer asset path"),
            ) {
                pending.push(set_edit(
                    index,
                    None,
                    LayerSlotPatch {
                        layer: Some(layer),
                        ..LayerSlotPatch::default()
                    },
                ));
            }
            ui.end_row();
            if index > 0 {
                ui.label(tr!("ed-matgraph-editor-layer-field-blend", "Blend"));
                if let Some(blend) = draft_field(
                    ui,
                    &mut state.drafts,
                    (index, "blend".to_string()),
                    slot.blend.as_deref().unwrap_or(""),
                    &tr!(
                        "ed-matgraph-editor-layer-field-blend-named",
                        "Blend function or asset path (empty: replace below)"
                    ),
                ) {
                    pending.push(set_edit(
                        index,
                        None,
                        LayerSlotPatch {
                            blend: Some(Some(blend).filter(|b| !b.trim().is_empty())),
                            ..LayerSlotPatch::default()
                        },
                    ));
                }
                ui.end_row();
                ui.label(tr!("ed-matgraph-editor-layer-field-mask", "Mask node"));
                if let Some(mask) = draft_field(
                    ui,
                    &mut state.drafts,
                    (index, "mask_node".to_string()),
                    slot.mask_node.as_deref().unwrap_or(""),
                    &tr!(
                        "ed-matgraph-editor-layer-field-mask-named",
                        "Mask node of this material (empty: none)"
                    ),
                ) {
                    pending.push(set_edit(
                        index,
                        None,
                        LayerSlotPatch {
                            mask_node: Some(Some(mask).filter(|m| !m.trim().is_empty())),
                            ..LayerSlotPatch::default()
                        },
                    ));
                }
                ui.end_row();
                ui.label(tr!("ed-matgraph-editor-layer-field-weight", "Weight"));
                let mut weight = slot.weight;
                let response = ui.add(egui::DragValue::new(&mut weight).range(0.0..=1.0).speed(0.01));
                let response = crate::a11y_audit::named_drag_value(
                    response,
                    &tr!(
                        "ed-matgraph-editor-layer-field-weight-named",
                        "Weight of layer { $name }",
                        name = slot.name
                    ),
                    f64::from(weight),
                );
                if response.changed() && weight.is_finite() {
                    pending.push(set_edit(
                        index,
                        Some(format!("layer-weight:{index}")),
                        LayerSlotPatch {
                            weight: Some(weight.clamp(0.0, 1.0)),
                            ..LayerSlotPatch::default()
                        },
                    ));
                }
                ui.end_row();
            }
        });
}

/// A typed value editor whose widgets carry `spoken` (and its component suffix) as their name.
fn value_ui(ui: &mut egui::Ui, value: &mut ParamValue, spoken: &str) -> bool {
    fn components(ui: &mut egui::Ui, values: &mut [f32], spoken: &str) -> bool {
        const AXES: [&str; 4] = ["x", "y", "z", "w"];
        values.iter_mut().zip(AXES).fold(false, |changed, (v, axis)| {
            let response = ui.add(egui::DragValue::new(v).speed(0.01));
            let shown = f64::from(*v);
            crate::a11y_audit::named_drag_value(response, &format!("{spoken} {axis}"), shown).changed()
                | changed
        })
    }
    match value {
        ParamValue::Float(x) => {
            let response = ui.add(egui::DragValue::new(x).speed(0.01));
            let shown = f64::from(*x);
            crate::a11y_audit::named_drag_value(response, spoken, shown).changed()
        }
        ParamValue::Vec2(v) => components(ui, v, spoken),
        ParamValue::Vec3(v) => components(ui, v, spoken),
        ParamValue::Vec4(v) => components(ui, v, spoken),
        ParamValue::Color(c) => {
            let response = ui.color_edit_button_rgb(c);
            crate::a11y_audit::name(response, egui::WidgetType::ColorButton, spoken).changed()
        }
    }
}

/// The selected entry's parameter and texture overrides on a material graph (stored in the
/// entry; other entries using the same layer asset keep their own values).
fn entry_overrides_ui(
    ui: &mut egui::Ui,
    state: &mut LayerPanelState,
    slot: &MaterialLayerSlot,
    index: usize,
    view: &LayerStackView,
    pending: &mut Vec<PendingEdit>,
) {
    let Some(entry) = view.entries.get(index) else {
        return;
    };
    egui::CollapsingHeader::new(tr!(
        "ed-matgraph-editor-layer-params",
        "Parameters of { $name }",
        name = slot.name
    ))
    .id_salt(("matgraph-layer-params", index))
    .default_open(true)
    .show(ui, |ui| {
        if entry.params.is_empty() && entry.textures.is_empty() {
            ui.weak(tr!(
                "ed-matgraph-editor-layer-no-params",
                "This layer declares no parameters or textures."
            ));
        }
        for row in &entry.params {
            ui.horizontal(|ui| {
                let mut on = slot.param_overrides.contains_key(&row.param);
                let check = crate::a11y_audit::bare_checkbox(
                    ui,
                    &mut on,
                    &tr!(
                        "ed-matgraph-editor-layer-override",
                        "Override { $param } on layer { $name }",
                        param = row.param,
                        name = slot.name
                    ),
                );
                ui.label(&row.param);
                if check.changed() {
                    let mut patch = LayerSlotPatch::default();
                    if on {
                        patch.set_params.insert(row.param.clone(), row.decl.value);
                    } else {
                        patch.clear_params.push(row.param.clone());
                    }
                    pending.push(set_edit(index, None, patch));
                }
                let mut value = row.decl.value;
                let spoken = tr!(
                    "ed-matgraph-editor-layer-param-value",
                    "{ $param } of layer { $name }",
                    param = row.param,
                    name = slot.name
                );
                let edited = ui
                    .add_enabled_ui(on, |ui| value_ui(ui, &mut value, &spoken))
                    .inner;
                if edited && value.is_finite() {
                    let mut patch = LayerSlotPatch::default();
                    patch.set_params.insert(row.param.clone(), row.decl.clamp(value));
                    pending.push(set_edit(
                        index,
                        Some(format!("layer-param:{index}:{}", row.param)),
                        patch,
                    ));
                }
            });
        }
        for row in &entry.textures {
            ui.horizontal(|ui| {
                ui.label(&row.texture);
                if let Some(path) = draft_field(
                    ui,
                    &mut state.drafts,
                    (index, format!("texture:{}", row.texture)),
                    slot.texture_overrides.get(&row.texture).unwrap_or(&row.path),
                    &tr!(
                        "ed-matgraph-editor-layer-texture",
                        "Texture { $texture } of layer { $name }",
                        texture = row.texture,
                        name = slot.name
                    ),
                ) {
                    let mut patch = LayerSlotPatch::default();
                    if path.trim().is_empty() {
                        patch.clear_textures.push(row.texture.clone());
                    } else {
                        patch.set_textures.insert(row.texture.clone(), path);
                    }
                    pending.push(set_edit(index, None, patch));
                }
            });
        }
    });
}

/// The edit that sets or clears instance overrides of composed layer parameters and textures,
/// checked against the composed parent.
fn instance_override_edit(
    parent: Arc<MaterialGraph>,
    merge_key: Option<String>,
    params: Vec<(String, Option<ParamValue>)>,
    textures: Vec<String>,
) -> PendingEdit {
    PendingEdit::new(
        tr!(
            "ed-matgraph-editor-layer-undo-instance",
            "instance layer override"
        ),
        merge_key,
        move |d| {
            for (name, value) in params {
                d.set_param_override_against(&parent, &name, value)?;
            }
            for name in textures {
                d.set_texture_override_against(&parent, &name, None)?;
            }
            Ok(())
        },
    )
}

/// The selected entry on an instance tab: its parameters, each inherited from the parent or
/// overridden by the instance, and Reset layer.
fn instance_entry_ui(
    ui: &mut egui::Ui,
    instance: &MaterialInstance,
    slot: &MaterialLayerSlot,
    index: usize,
    view: &LayerStackView,
    pending: &mut Vec<PendingEdit>,
) {
    let (Some(entry), Some(parent)) = (view.entries.get(index), view.composed.clone()) else {
        return;
    };
    egui::CollapsingHeader::new(tr!(
        "ed-matgraph-editor-layer-params",
        "Parameters of { $name }",
        name = slot.name
    ))
    .id_salt(("matgraph-layer-instance-params", index))
    .default_open(true)
    .show(ui, |ui| {
        for row in &entry.params {
            ui.horizontal(|ui| {
                let current = instance.params.get(&row.scoped).copied();
                let mut on = current.is_some();
                let check = crate::a11y_audit::bare_checkbox(
                    ui,
                    &mut on,
                    &tr!(
                        "ed-matgraph-editor-layer-override",
                        "Override { $param } on layer { $name }",
                        param = row.param,
                        name = slot.name
                    ),
                );
                ui.label(&row.param);
                if check.changed() {
                    let value = on.then_some(row.decl.value);
                    pending.push(instance_override_edit(
                        parent.clone(),
                        None,
                        vec![(row.scoped.clone(), value)],
                        Vec::new(),
                    ));
                }
                let mut value = current.unwrap_or(row.decl.value);
                let spoken = tr!(
                    "ed-matgraph-editor-layer-param-value",
                    "{ $param } of layer { $name }",
                    param = row.param,
                    name = slot.name
                );
                let edited = ui
                    .add_enabled_ui(on, |ui| value_ui(ui, &mut value, &spoken))
                    .inner;
                if edited && value.is_finite() {
                    pending.push(instance_override_edit(
                        parent.clone(),
                        Some(format!("layer-instance:{}", row.scoped)),
                        vec![(row.scoped.clone(), Some(value))],
                        Vec::new(),
                    ));
                }
                if current.is_none() {
                    ui.weak(tr!("ed-matgraph-editor-layer-inherited", "inherited"));
                }
            });
        }
        let params: Vec<(String, Option<ParamValue>)> = entry
            .params
            .iter()
            .filter(|r| instance.params.contains_key(&r.scoped))
            .map(|r| (r.scoped.clone(), None))
            .collect();
        let textures: Vec<String> = entry
            .textures
            .iter()
            .filter(|r| instance.textures.contains_key(&r.scoped))
            .map(|r| r.scoped.clone())
            .collect();
        let reset = ui.add_enabled(
            !params.is_empty() || !textures.is_empty(),
            egui::Button::new(tr!("ed-matgraph-editor-layer-reset-entry", "Reset layer")),
        );
        let reset = crate::a11y_audit::name(
            reset,
            egui::WidgetType::Button,
            &tr!(
                "ed-matgraph-editor-layer-reset-entry-named",
                "Reset layer { $name } to the parent",
                name = slot.name
            ),
        );
        if reset.clicked() {
            pending.push(instance_override_edit(parent.clone(), None, params, textures));
        }
    });
}

/// Reset stack: clears every instance override of every entry's parameters and textures.
fn reset_stack_ui(
    ui: &mut egui::Ui,
    instance: &MaterialInstance,
    view: &LayerStackView,
    pending: &mut Vec<PendingEdit>,
) {
    let Some(parent) = view.composed.clone() else {
        return;
    };
    let params: Vec<(String, Option<ParamValue>)> = view
        .entries
        .iter()
        .flat_map(|e| &e.params)
        .filter(|r| instance.params.contains_key(&r.scoped))
        .map(|r| (r.scoped.clone(), None))
        .collect();
    let textures: Vec<String> = view
        .entries
        .iter()
        .flat_map(|e| &e.textures)
        .filter(|r| instance.textures.contains_key(&r.scoped))
        .map(|r| r.scoped.clone())
        .collect();
    ui.weak(tr!(
        "ed-matgraph-editor-layer-instance-note",
        "Entries come from the parent; open it to add, remove or reorder layers."
    ));
    let reset = ui.add_enabled(
        !params.is_empty() || !textures.is_empty(),
        egui::Button::new(tr!(
            "ed-matgraph-editor-layer-reset-stack",
            "Reset stack to parent"
        )),
    );
    let reset = crate::a11y_audit::name(
        reset,
        egui::WidgetType::Button,
        &tr!(
            "ed-matgraph-editor-layer-reset-stack-named",
            "Reset every layer override to the parent"
        ),
    );
    if reset.clicked() {
        pending.push(instance_override_edit(parent, None, params, textures));
    }
}
