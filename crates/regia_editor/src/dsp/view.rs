// SPDX-License-Identifier: MPL-2.0
//! The DSP Graph dock canvas (spec 130 § 17, ADR-15103).
//!
//! The mixer projection and the open audio patch are drawn on the shared graph kit. Pan, zoom,
//! selection, framing and reroute points live on this resource: they are not written into the
//! document and they are not undo entries. Node moves and patch edits go through the existing
//! document commands. When the open patch stores an older version and its body can be edited,
//! Upgrade patch writes the current serializer as one undo entry before further edits. The snarl
//! widget is painted and named, and its pins are left out of the tab order so Tab keeps walking
//! the registered controls.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use egui_snarl::ui::{PinInfo, SnarlPin, SnarlStyle, SnarlViewer, SnarlWidget};
use egui_snarl::{InPin, InPinId, NodeId, OutPin, OutPinId, Snarl};
use regia_audio::BusLayout;
use regia_audio::bus_meter::BusMeterReading;
use regia_audio::dsp_graph::{AudioGraphDef, LayoutPos};
use regia_ecs::prelude::*;

use super::canvas::{CanvasGraph, CanvasNode, NodeData, WireData};
use super::reload::{ReloadClass, classify};
use crate::audio_patch_panel::AudioPatchPanel;
use crate::graph_kit::overlay::{self, PinKey, RecordedPin, SharedPins};

const PAGE: usize = 32;
const ZOOM_MIN: f32 = 0.25;
const ZOOM_MAX: f32 = 4.0;
const ZOOM_STEP: f32 = 1.25;
const CELL_X: f32 = 220.0;
const CELL_Y: f32 = 80.0;

/// One node the canvas draws. Authored positions stay in document space.
#[derive(Clone)]
struct ShownNode {
    title: String,
    index: usize,
    inputs: usize,
    outputs: usize,
    meter: Option<f32>,
    problem: bool,
    authored: Option<LayoutPos>,
}

struct CachedGraph {
    fingerprint: u64,
    snarl: Snarl<ShownNode>,
    order: Vec<(String, NodeId)>,
}

/// A projection kept across frames. Rebuilt when its source hash changes; meters are patched in.
struct HeldGraph {
    hash: u64,
    graph: CanvasGraph,
}

/// View state for the mixer and patch canvases. Not a document and not an undo entry.
#[derive(Resource)]
pub(crate) struct DspCanvasView {
    mixer_zoom: f32,
    mixer_pan: egui::Vec2,
    mixer_selected: Option<String>,
    mixer_framed: Option<String>,
    mixer_page: usize,
    patch_zoom: f32,
    patch_pan: egui::Vec2,
    patch_selected: Option<String>,
    patch_framed: Option<String>,
    patch_page: usize,
    mixer_cache: Option<CachedGraph>,
    patch_cache: Option<CachedGraph>,
    mixer_held: Option<HeldGraph>,
    patch_held: Option<HeldGraph>,
    /// Mixer node position while a drag or a focused field has not committed.
    pending_move: Option<(String, f32, f32)>,
    /// Patch parameter max while a drag or a focused field has not committed.
    pending_param: Option<(usize, f32)>,
    last_meter_px: f32,
    last_pos: BTreeMap<String, (f32, f32)>,
    last_framed: Option<String>,
    reroutes: Vec<(String, String)>,
    dsp_conflict: bool,
    dsp_disk: Vec<u8>,
}

impl Default for DspCanvasView {
    fn default() -> Self {
        Self {
            mixer_zoom: 1.0,
            mixer_pan: egui::Vec2::ZERO,
            mixer_selected: None,
            mixer_framed: None,
            mixer_page: 0,
            patch_zoom: 1.0,
            patch_pan: egui::Vec2::ZERO,
            patch_selected: None,
            patch_framed: None,
            patch_page: 0,
            mixer_cache: None,
            patch_cache: None,
            mixer_held: None,
            patch_held: None,
            pending_move: None,
            pending_param: None,
            last_meter_px: 8.0,
            last_pos: BTreeMap::new(),
            last_framed: None,
            reroutes: Vec::new(),
            dsp_conflict: false,
            dsp_disk: Vec::new(),
        }
    }
}

#[cfg(test)]
impl DspCanvasView {
    /// The meter bar height from the last draw, in points.
    #[must_use]
    pub(crate) fn meter_px(&self) -> f32 {
        self.last_meter_px
    }

    /// The node the last draw framed, when framing was requested.
    #[must_use]
    pub(crate) fn last_framed(&self) -> Option<&str> {
        self.last_framed.as_deref()
    }

    /// The drawn top-left of `key` after the last draw, in canvas points.
    #[must_use]
    pub(crate) fn node_pos(&self, key: &str) -> Option<(f32, f32)> {
        self.last_pos.get(key).copied()
    }

    /// Moves the mixer pan. View state only.
    pub(crate) fn nudge_pan(&mut self, dx: f32, dy: f32) {
        self.mixer_pan.x += dx;
        self.mixer_pan.y += dy;
    }

    /// Records a view-state reroute. The document and the undo stack are left alone.
    pub(crate) fn push_reroute(&mut self, from: impl Into<String>, to: impl Into<String>) {
        self.reroutes.push((from.into(), to.into()));
    }

    /// How many view-state reroutes are recorded.
    #[must_use]
    pub(crate) fn reroute_count(&self) -> usize {
        self.reroutes.len()
    }

    /// Whether a DSP disk conflict is waiting.
    #[must_use]
    pub(crate) fn dsp_conflict(&self) -> bool {
        self.dsp_conflict
    }

    /// Clears a DSP disk conflict without writing.
    pub(crate) fn keep_dsp_mine(&mut self) {
        self.dsp_conflict = false;
    }
}

struct CanvasViewer {
    signal: egui::Color32,
    error: egui::Color32,
    meter_px: f32,
    /// Pin centers recorded while the disabled snarl paints. The widget stays out of tab order.
    pins: SharedPins,
    /// Graph space to screen space for this frame.
    to_global: egui::emath::TSTransform,
}

impl SnarlViewer<ShownNode> for CanvasViewer {
    fn title(&mut self, node: &ShownNode) -> String {
        node.title.clone()
    }

    fn inputs(&mut self, node: &ShownNode) -> usize {
        node.inputs
    }

    fn outputs(&mut self, node: &ShownNode) -> usize {
        node.outputs
    }

    fn show_input(
        &mut self,
        pin: &InPin,
        _ui: &mut egui::Ui,
        _snarl: &mut Snarl<ShownNode>,
    ) -> impl SnarlPin + 'static {
        RecordedPin::new(
            PinInfo::circle().with_fill(self.signal),
            PinKey::In(pin.id),
            Arc::clone(&self.pins),
        )
    }

    fn show_output(
        &mut self,
        pin: &OutPin,
        _ui: &mut egui::Ui,
        _snarl: &mut Snarl<ShownNode>,
    ) -> impl SnarlPin + 'static {
        RecordedPin::new(
            PinInfo::circle().with_fill(self.signal),
            PinKey::Out(pin.id),
            Arc::clone(&self.pins),
        )
    }

    fn current_transform(&mut self, to_global: &mut egui::emath::TSTransform, _snarl: &mut Snarl<ShownNode>) {
        self.to_global = *to_global;
    }

    fn has_body(&mut self, node: &ShownNode) -> bool {
        node.meter.is_some() || node.problem
    }

    fn show_body(
        &mut self,
        node: NodeId,
        _inputs: &[InPin],
        _outputs: &[OutPin],
        ui: &mut egui::Ui,
        snarl: &mut Snarl<ShownNode>,
    ) {
        let Some(shown) = snarl.get_node(node) else {
            return;
        };
        let meter = shown.meter;
        let problem = shown.problem;
        if let Some(level) = meter {
            let width = ui.available_width().max(1.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(width, self.meter_px), egui::Sense::hover());
            let filled =
                egui::Rect::from_min_size(rect.min, egui::vec2(width * level.clamp(0.0, 1.0), self.meter_px));
            ui.painter().rect_filled(filled, 0.0, self.signal);
        }
        if problem {
            ui.colored_label(self.error, tr!("ed-dsp-view-problem", "Problem"));
        }
    }
}

/// Draws the mixer canvas when a DSP document is open and the patch canvas when a patch is open.
pub(crate) fn draw(ui: &mut egui::Ui, world: &mut World) {
    let _span = tracing::debug_span!("editor.dsp_canvas_draw").entered();
    let scale = ui_scale(world);
    let meter_px = 8.0 * scale;
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let signal = tokens.signal;
    let error = tokens.error;
    drop(tokens);

    let notes = world
        .get_resource::<super::doc::DspGraphPanel>()
        .and_then(|panel| panel.doc())
        .map(|doc| doc.def.layout.notes.len())
        .unwrap_or(0);
    let graph_on_disk = world
        .get_resource::<super::doc::DspGraphPanel>()
        .and_then(|panel| panel.doc())
        .is_some_and(|doc| doc.original.is_some());
    let patch_on_disk = world
        .get_resource::<AudioPatchPanel>()
        .is_some_and(|panel| panel.view().is_some());
    // The parameter drag does not pass upgrade, so an older editable body cannot save until this
    // control writes the current serializer.
    let offer_upgrade = world.get_resource::<AudioPatchPanel>().is_some_and(|panel| {
        panel
            .view()
            .is_some_and(|view| view.body_error.is_none() && view.version < regia_audio::PATCH_VERSION)
    });

    let mut view = world.remove_resource::<DspCanvasView>().unwrap_or_default();
    view.last_meter_px = meter_px;
    view.last_pos.clear();
    refresh_mixer_held(&mut view, world);
    refresh_patch_held(&mut view, world);
    let mixer_held = view.mixer_held.take();
    let patch_held = view.patch_held.take();
    let mut regs = Vec::new();
    let param_max = patch_parameter_maxes(world);
    let mut gesture = Gesture::default();
    let mut note_graph: Option<Vec<u8>> = None;
    let mut take_graph = false;
    let mut upgrade_patch = false;
    let style = CanvasStyle {
        scale,
        meter_px,
        signal,
        error,
    };

    let mut mixer_cuts = Vec::new();
    let mut mixer_drop = None;
    if let Some(held) = mixer_held.as_ref() {
        let graph = &held.graph;
        {
            let mut input = CanvasInput {
                regs: &mut regs,
                gesture: &mut gesture,
            };
            (mixer_cuts, mixer_drop) =
                draw_side(ui, &mut view, graph, Side::Mixer, style, &mut input, &param_max);
        }
        ui.label(tr!("ed-dsp-view-notes", "Notes ({ $count })", count = notes));
        for (from, to) in &view.reroutes {
            ui.label(tr!(
                "ed-dsp-view-reroute",
                "Reroute { $from } to { $to }",
                from = from,
                to = to
            ));
        }
        if view.dsp_conflict {
            ui.horizontal(|ui| {
                let keep = ui.button(tr!("ed-dsp-view-keep-mine", "Keep mine"));
                regs.push(("canvas.mixer.keep_mine".to_owned(), keep.id));
                if keep.clicked() {
                    view.dsp_conflict = false;
                }
                let take = ui.button(tr!("ed-dsp-view-take-theirs", "Take theirs"));
                regs.push(("canvas.mixer.take_theirs".to_owned(), take.id));
                if take.clicked() {
                    take_graph = true;
                }
            });
        }
    }
    if let Some(held) = patch_held.as_ref() {
        let graph = &held.graph;
        let mut input = CanvasInput {
            regs: &mut regs,
            gesture: &mut gesture,
        };
        let (_patch_cuts, _) = draw_side(ui, &mut view, graph, Side::Patch, style, &mut input, &param_max);
    }
    if crate::audio_patch_panel::patch_conflict(world) {
        ui.horizontal(|ui| {
            let keep = ui.button(tr!("ed-dsp-view-keep-mine", "Keep mine"));
            regs.push(("canvas.patch.keep_mine".to_owned(), keep.id));
            if keep.clicked() {
                crate::audio_patch_panel::keep_patch_mine(world);
            }
            let take = ui.button(tr!("ed-dsp-view-take-theirs", "Take theirs"));
            regs.push(("canvas.patch.take_theirs".to_owned(), take.id));
            if take.clicked() {
                crate::audio_patch_panel::take_patch_theirs(world);
            }
        });
    }
    if graph_on_disk {
        let response = ui.button(tr!("ed-dsp-view-check-graph", "Check graph file"));
        regs.push(("canvas.check_graph".to_owned(), response.id));
        if response.clicked() {
            note_graph = super::doc::read_open_graph_bytes(world);
        }
    }
    if patch_on_disk {
        let response = ui.button(tr!("ed-dsp-view-check-patch", "Check patch file"));
        regs.push(("canvas.check_patch".to_owned(), response.id));
        if response.clicked() {
            crate::audio_patch_panel::read_open_patch_disk(world);
        }
    }
    if offer_upgrade {
        let response = ui.button(tr!("ed-dsp-view-upgrade-patch", "Upgrade patch"));
        regs.push(("canvas.patch.upgrade".to_owned(), response.id));
        if response.clicked() {
            upgrade_patch = true;
        }
    }

    view.mixer_held = mixer_held;
    view.patch_held = patch_held;
    world.insert_resource(view);
    if !mixer_cuts.is_empty() {
        let ops: Vec<super::doc::DspOp> = mixer_cuts
            .into_iter()
            .map(super::doc::DspOp::RemoveModulation)
            .collect();
        // The snarl stays disabled. The stroke is one undo, applied after the view is stored.
        let _ = super::doc::edit_graph_labeled(world, "cut wires", &ops);
    }
    if let Some(path) = mixer_drop
        && let Err(error) = super::doc::drop_patch(world, &path)
        && let Some(mut panel) = world.get_resource_mut::<super::doc::DspGraphPanel>()
    {
        panel.last_error = Some(error);
    }
    if let Some(mut panel) = world.get_resource_mut::<super::doc::DspGraphPanel>() {
        for (name, id) in regs {
            super::panel::remember(&mut panel.ui, name, id);
        }
    }
    if let Some(bytes) = note_graph {
        note_dsp_disk(world, &bytes);
    }
    if take_graph {
        take_dsp_theirs(world);
    }
    if upgrade_patch
        && let Err(err) =
            crate::audio_patch_panel::edit_open_patch(world, &serde_json::json!({ "upgrade": true }))
    {
        tracing::debug!("dsp canvas patch upgrade was not applied: {}", err.message);
    }
    apply_gesture(world, gesture);
}

/// A selected-node edit collected while the canvas resource was out of the world.
///
/// A drag stores its live value on [`DspCanvasView`] and lands here only when the gesture ends,
/// so one drag is one document command.
#[derive(Default)]
struct Gesture {
    move_node: Option<(String, f32, f32)>,
    param_max: Option<(usize, f32)>,
}

/// Theme scale and colors for one canvas draw. Copied out of the token arc so the draw does not hold it.
#[derive(Clone, Copy)]
struct CanvasStyle {
    scale: f32,
    meter_px: f32,
    signal: egui::Color32,
    error: egui::Color32,
}

/// Keyboard ids and the in-progress drag for one canvas draw.
struct CanvasInput<'a> {
    regs: &'a mut Vec<(String, egui::Id)>,
    gesture: &'a mut Gesture,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Mixer,
    Patch,
}

fn draw_side(
    ui: &mut egui::Ui,
    view: &mut DspCanvasView,
    graph: &CanvasGraph,
    side: Side,
    style: CanvasStyle,
    input: &mut CanvasInput<'_>,
    param_max: &BTreeMap<usize, f32>,
) -> (Vec<usize>, Option<String>) {
    let CanvasStyle {
        scale,
        meter_px,
        signal,
        error,
    } = style;
    let CanvasInput { regs, gesture } = input;
    let mix_output = tr!("ed-dsp-view-mix-output", "Mix output");
    let count = graph.nodes.len();
    let name = match side {
        Side::Mixer => tr!(
            "ed-dsp-view-dsp-mixer-canvas",
            "DSP mixer canvas, { $count } nodes",
            count = count
        ),
        Side::Patch => tr!(
            "ed-dsp-view-audio-patch-canvas",
            "Audio patch canvas, { $count } nodes",
            count = count
        ),
    };
    let salt = match side {
        Side::Mixer => "mixer",
        Side::Patch => "patch",
    };
    let fingerprint = fingerprint(graph);
    let (zoom, pan, framed, mut page) = match side {
        Side::Mixer => (
            view.mixer_zoom,
            view.mixer_pan,
            view.mixer_framed.clone(),
            view.mixer_page,
        ),
        Side::Patch => (
            view.patch_zoom,
            view.patch_pan,
            view.patch_framed.clone(),
            view.patch_page,
        ),
    };
    let selected = match side {
        Side::Mixer => view.mixer_selected.clone(),
        Side::Patch => view.patch_selected.clone(),
    };
    let pending_move = match side {
        Side::Mixer => view.pending_move.clone(),
        Side::Patch => None,
    };
    let mut positions = BTreeMap::new();
    let mut authored = None;
    let (window, order_len, frame_id, cuts, dropped) = {
        let cache = match side {
            Side::Mixer => &mut view.mixer_cache,
            Side::Patch => &mut view.patch_cache,
        };
        if cache
            .as_ref()
            .is_none_or(|cached| cached.fingerprint != fingerprint)
        {
            let (snarl, order) = build_snarl(graph, &mix_output);
            *cache = Some(CachedGraph {
                fingerprint,
                snarl,
                order,
            });
        } else if let Some(cached) = cache.as_mut() {
            refresh_nodes(&mut cached.snarl, &cached.order, graph, &mix_output);
        }
        let Some(cache) = cache.as_mut() else {
            return (Vec::new(), None);
        };
        place(
            &mut cache.snarl,
            &cache.order,
            zoom,
            pan,
            scale,
            pending_move.as_ref().map(|(key, x, y)| (key.as_str(), *x, *y)),
        );
        let order_len = cache.order.len();
        for (key, id) in &cache.order {
            if let Some(node) = cache.snarl.get_node_info(*id) {
                positions.insert(key.clone(), (node.pos.x, node.pos.y));
            }
        }
        let frame_id = framed.as_ref().and_then(|key| {
            cache
                .order
                .iter()
                .find(|(candidate, _)| candidate == key)
                .map(|(_, id)| *id)
        });
        let pages = order_len.div_ceil(PAGE).max(1);
        page = page.min(pages.saturating_sub(1));
        let start = page * PAGE;
        let end = (start + PAGE).min(order_len);
        let window: Vec<(String, String)> = cache.order[start..end]
            .iter()
            .filter_map(|(key, id)| {
                cache
                    .snarl
                    .get_node(*id)
                    .map(|node| (key.clone(), node.title.clone()))
            })
            .collect();
        if let Some(key) = selected.as_deref()
            && let Some((_, id)) = cache.order.iter().find(|(candidate, _)| candidate == key)
            && let Some(node) = cache.snarl.get_node(*id)
        {
            let at = node.authored.unwrap_or(LayoutPos {
                x: node.index as f32 * CELL_X,
                y: node.index as f32 * CELL_Y,
            });
            authored = Some((at.x, at.y));
        }
        let height = (200.0 * scale).clamp(120.0, 480.0);
        let width = ui.available_width().max(240.0);
        let order = cache.order.clone();
        let mut cuts = Vec::new();
        let mut dropped = None;
        ui.allocate_ui(egui::vec2(width, height), |ui| {
            // Pins stay out of the tab order. The node buttons and zoom buttons are the keyboard surface.
            // The widget stays disabled. An Alt stroke that starts inside this rect still cuts wires.
            // A content drop uses the same rect: a disabled widget does not report the pointer.
            ui.add_enabled_ui(false, |ui| {
                let style = SnarlStyle {
                    collapsible: Some(false),
                    ..SnarlStyle::new()
                };
                let widget = SnarlWidget::new().id_salt(("dsp-canvas", salt)).style(style);
                let pins: SharedPins = Arc::new(Mutex::new(crate::graph_kit::overlay::PinMap::default()));
                let mut viewer = CanvasViewer {
                    signal,
                    error,
                    meter_px,
                    pins: Arc::clone(&pins),
                    to_global: egui::emath::TSTransform::IDENTITY,
                };
                let response = crate::graph_kit::canvas::show(
                    ui,
                    &widget,
                    &mut cache.snarl,
                    &mut viewer,
                    frame_id,
                    &name,
                );
                let read = crate::graph_kit::connect_feedback::PointerRead::read(ui.ctx());
                let inside = read.origin.is_some_and(|at| response.rect.contains(at));
                if inside {
                    let recorded = overlay::lock(&pins).pins();
                    let empty: &[(PinKey, egui::Pos2)] = &[];
                    if let Some(stroke) = crate::graph_kit::interaction::take_released_stroke(
                        ui.ctx(),
                        egui::Id::new(("dsp-wire-cut", salt)),
                        &read,
                        viewer.to_global,
                        empty,
                        |_| Vec::new(),
                    ) && side == Side::Mixer
                    {
                        let wires = mixer_modulation_ends(graph, &order, &recorded);
                        cuts = modulation_cut_indices(&stroke, &wires);
                    }
                }
                if side == Side::Mixer {
                    dropped = released_patch(ui, &response);
                }
            });
        });
        (window, order_len, frame_id, cuts, dropped)
    };
    for (key, pos) in positions {
        view.last_pos.insert(key, pos);
    }
    if frame_id.is_some() {
        view.last_framed = framed;
    }
    let pages = order_len.div_ceil(PAGE).max(1);
    match side {
        Side::Mixer => {
            view.mixer_framed = None;
            view.mixer_page = page;
        }
        Side::Patch => {
            view.patch_framed = None;
            view.patch_page = page;
        }
    }
    let prefix = match side {
        Side::Mixer => "canvas.mixer",
        Side::Patch => "canvas.patch",
    };
    ui.horizontal_wrapped(|ui| {
        if order_len > PAGE {
            let prev = ui.button(tr!("ed-dsp-view-previous-nodes", "Previous nodes"));
            regs.push((format!("{prefix}.page_prev"), prev.id));
            if prev.clicked() && page > 0 {
                match side {
                    Side::Mixer => view.mixer_page = page - 1,
                    Side::Patch => view.patch_page = page - 1,
                }
            }
        }
        for (key, title) in &window {
            let response = ui.button(title);
            regs.push((format!("canvas.node.{key}"), response.id));
            if response.clicked() {
                match side {
                    Side::Mixer => {
                        view.mixer_selected = Some(key.clone());
                        view.mixer_framed = Some(key.clone());
                    }
                    Side::Patch => {
                        view.patch_selected = Some(key.clone());
                        view.patch_framed = Some(key.clone());
                    }
                }
            }
        }
        if order_len > PAGE {
            let next = ui.button(tr!("ed-dsp-view-next-nodes", "Next nodes"));
            regs.push((format!("{prefix}.page_next"), next.id));
            if next.clicked() && page + 1 < pages {
                match side {
                    Side::Mixer => view.mixer_page = page + 1,
                    Side::Patch => view.patch_page = page + 1,
                }
            }
        }
    });
    ui.horizontal(|ui| {
        let zoom_in = ui.button(tr!("ed-dsp-view-zoom-in", "Zoom in"));
        regs.push((format!("{prefix}.zoom_in"), zoom_in.id));
        let zoom_out = ui.button(tr!("ed-dsp-view-zoom-out", "Zoom out"));
        regs.push((format!("{prefix}.zoom_out"), zoom_out.id));
        if zoom_in.clicked() {
            bump_zoom(view, side, ZOOM_STEP);
        }
        if zoom_out.clicked() {
            bump_zoom(view, side, 1.0 / ZOOM_STEP);
        }
    });
    match side {
        Side::Mixer => {
            if let (Some(key), Some((x, y))) = (selected, authored) {
                drag_mixer(ui, view, &key, x, y, regs, gesture);
            }
        }
        Side::Patch => {
            if let Some(key) = selected {
                drag_patch(ui, view, &key, param_max, regs, gesture);
            }
        }
    }
    (cuts, dropped)
}

/// A content drop released inside the disabled canvas rect. The patch canvas does not call this,
/// so it cannot take a payload meant for the mixer.
fn released_patch(ui: &egui::Ui, response: &egui::Response) -> Option<String> {
    let (released, at) = ui
        .ctx()
        .input(|input| (input.pointer.any_released(), input.pointer.latest_pos()));
    if !released || !at.is_some_and(|point| response.rect.contains(point)) {
        return None;
    }
    let payload = egui::DragAndDrop::take_payload::<crate::dnd::ContentDrag>(ui.ctx())?;
    crate::inspector::impls::asset_drop_verdict("*.audiopatch.ron", &payload.path, payload.kind).ok()?;
    Some(payload.path.clone())
}

/// Modulation wires as `(index, output center, input center)` from the pins the snarl recorded.
fn mixer_modulation_ends(
    graph: &CanvasGraph,
    order: &[(String, NodeId)],
    recorded: &[(PinKey, egui::Pos2)],
) -> Vec<(usize, egui::Pos2, egui::Pos2)> {
    let id_of = |key: &str| order.iter().find(|(name, _)| name == key).map(|(_, id)| *id);
    graph
        .wires
        .iter()
        .filter_map(|wire| {
            let WireData::Modulation { index, .. } = &wire.data else {
                return None;
            };
            let from = id_of(&wire.from)?;
            let to = id_of(&wire.to)?;
            let a = crate::graph_kit::interaction::recorded_pos(
                recorded,
                PinKey::Out(OutPinId {
                    node: from,
                    output: 0,
                }),
            )?;
            let b = crate::graph_kit::interaction::recorded_pos(
                recorded,
                PinKey::In(InPinId { node: to, input: 0 }),
            )?;
            Some((*index, a, b))
        })
        .collect()
}

/// Modulation indices `stroke` crosses, highest index first so each removal stays in range.
#[must_use]
pub(crate) fn modulation_cut_indices(
    stroke: &[egui::Pos2],
    wires: &[(usize, egui::Pos2, egui::Pos2)],
) -> Vec<usize> {
    let mut cut =
        crate::graph_kit::interaction::plan_cut(stroke, wires.iter().map(|(index, a, b)| (*index, *a, *b)));
    cut.sort_unstable_by(|a, b| b.cmp(a));
    cut.dedup();
    cut
}

fn bump_zoom(view: &mut DspCanvasView, side: Side, factor: f32) {
    let slot = match side {
        Side::Mixer => &mut view.mixer_zoom,
        Side::Patch => &mut view.patch_zoom,
    };
    *slot = (*slot * factor).clamp(ZOOM_MIN, ZOOM_MAX);
}

fn drag_mixer(
    ui: &mut egui::Ui,
    view: &mut DspCanvasView,
    key: &str,
    x0: f32,
    y0: f32,
    regs: &mut Vec<(String, egui::Id)>,
    gesture: &mut Gesture,
) {
    let pending = view
        .pending_move
        .as_ref()
        .filter(|(pending_key, _, _)| pending_key == key)
        .map(|(_, x, y)| (*x, *y));
    let mut x = pending.map(|(x, _)| x).unwrap_or(x0);
    let mut y = pending.map(|(_, y)| y).unwrap_or(y0);
    let x_label = tr!("ed-dsp-view-position-x", "x");
    let y_label = tr!("ed-dsp-view-position-y", "y");
    let (rx, ry) = ui
        .horizontal(|ui| {
            let rx = ui.add(egui::DragValue::new(&mut x).prefix(format!("{x_label} ")));
            regs.push((format!("canvas.move.{key}.x"), rx.id));
            let ry = ui.add(egui::DragValue::new(&mut y).prefix(format!("{y_label} ")));
            regs.push((format!("canvas.move.{key}.y"), ry.id));
            (rx, ry)
        })
        .inner;
    note_move(
        ui,
        view,
        MoveFields {
            key,
            x0,
            y0,
            x,
            y,
            rx: &rx,
            ry: &ry,
        },
        gesture,
    );
}

/// The position fields of one selected node, for the gesture that has not landed yet.
struct MoveFields<'a> {
    key: &'a str,
    x0: f32,
    y0: f32,
    x: f32,
    y: f32,
    rx: &'a egui::Response,
    ry: &'a egui::Response,
}

fn note_move(ui: &egui::Ui, view: &mut DspCanvasView, fields: MoveFields<'_>, gesture: &mut Gesture) {
    let MoveFields {
        key,
        x0,
        y0,
        x,
        y,
        rx,
        ry,
    } = fields;
    if !x.is_finite() || !y.is_finite() {
        return;
    }
    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        if view
            .pending_move
            .as_ref()
            .is_some_and(|(pending_key, _, _)| pending_key == key)
        {
            view.pending_move = None;
        }
        return;
    }
    let live = rx.dragged() || ry.dragged() || rx.has_focus() || ry.has_focus();
    let stopped = rx.drag_stopped() || ry.drag_stopped() || rx.lost_focus() || ry.lost_focus();
    if live {
        let same = view
            .pending_move
            .as_ref()
            .is_some_and(|(pending_key, px, py)| pending_key == key && *px == x && *py == y);
        if !same {
            view.pending_move = Some((key.to_owned(), x, y));
        }
    }
    if stopped {
        if view
            .pending_move
            .as_ref()
            .is_some_and(|(pending_key, _, _)| pending_key == key)
        {
            view.pending_move = None;
        }
        if x != x0 || y != y0 {
            gesture.move_node = Some((key.to_owned(), x, y));
        }
    }
}

fn drag_patch(
    ui: &mut egui::Ui,
    view: &mut DspCanvasView,
    key: &str,
    param_max: &BTreeMap<usize, f32>,
    regs: &mut Vec<(String, egui::Id)>,
    gesture: &mut Gesture,
) {
    let Some(index) = key
        .strip_prefix("param:")
        .and_then(|rest| rest.parse::<usize>().ok())
    else {
        return;
    };
    let Some(&stored) = param_max.get(&index) else {
        return;
    };
    let pending = view
        .pending_param
        .as_ref()
        .filter(|(pending_index, _)| *pending_index == index)
        .map(|(_, max)| *max);
    let mut max = pending.unwrap_or(stored);
    let label = tr!("ed-dsp-view-parameter-max", "max");
    let response = ui
        .horizontal(|ui| {
            let response = ui.add(egui::DragValue::new(&mut max).prefix(format!("{label} ")));
            regs.push((format!("canvas.param.{index}.max"), response.id));
            response
        })
        .inner;
    if !max.is_finite() {
        return;
    }
    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        if view
            .pending_param
            .as_ref()
            .is_some_and(|(pending_index, _)| *pending_index == index)
        {
            view.pending_param = None;
        }
        return;
    }
    let live = response.dragged() || response.has_focus();
    let stopped = response.drag_stopped() || response.lost_focus();
    if live && view.pending_param != Some((index, max)) {
        view.pending_param = Some((index, max));
    }
    if stopped {
        if view
            .pending_param
            .as_ref()
            .is_some_and(|(pending_index, _)| *pending_index == index)
        {
            view.pending_param = None;
        }
        if max != stored {
            gesture.param_max = Some((index, max));
        }
    }
}

fn apply_gesture(world: &mut World, gesture: Gesture) {
    if let Some((key, x, y)) = gesture.move_node
        && let Err(err) =
            super::doc::edit_graph(world, &[super::doc::DspOp::MoveNode(key, LayoutPos { x, y })])
    {
        tracing::debug!("dsp canvas move was not applied: {}", err.message);
    }
    if let Some((index, max)) = gesture.param_max
        && let Err(err) = crate::audio_patch_panel::edit_open_patch(
            world,
            &serde_json::json!({
                "upgrade": open_patch_needs_upgrade(world),
                "ops": [{
                    "op": "set_parameter",
                    "index": index,
                    "max": max
                }]
            }),
        )
    {
        tracing::debug!("dsp canvas parameter edit was not applied: {}", err.message);
    }
}

/// A canvas field edit writes the current serializer when the open file is older.
///
/// The agent method still requires its caller to pass `upgrade`. The canvas is the edit itself.
fn open_patch_needs_upgrade(world: &World) -> bool {
    world
        .get_resource::<AudioPatchPanel>()
        .and_then(|panel| panel.view())
        .is_some_and(|view| view.version < view.engine_version)
}

fn patch_parameter_maxes(world: &World) -> BTreeMap<usize, f32> {
    let mut map = BTreeMap::new();
    let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
        return map;
    };
    let Some(view) = panel.view() else {
        return map;
    };
    for (index, param) in view.parameters.iter().enumerate() {
        map.insert(index, param.max);
    }
    map
}

fn fnv_feed(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x100000001b3);
    }
    *hash ^= 0xff;
    *hash = hash.wrapping_mul(0x100000001b3);
}

fn refresh_mixer_held(view: &mut DspCanvasView, world: &World) {
    let Some(def_hash) = dsp_structure_hash(world) else {
        view.mixer_held = None;
        return;
    };
    let routing = match world.get_resource::<crate::audio_mixer_panel::AudioMixerPanel>() {
        Some(panel) if panel.has_canvas_routing() => panel.canvas_routing_hash(),
        _ => 0x0000_0D3F_4A17_u64,
    };
    let hash = def_hash ^ routing.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    if view.mixer_held.as_ref().is_some_and(|held| held.hash == hash) {
        apply_bus_meters(view, world);
        return;
    }
    match mixer_projection(world) {
        Some(graph) => view.mixer_held = Some(HeldGraph { hash, graph }),
        None => view.mixer_held = None,
    }
}

fn apply_bus_meters(view: &mut DspCanvasView, world: &World) {
    let Some(panel) = world.get_resource::<crate::audio_mixer_panel::AudioMixerPanel>() else {
        return;
    };
    let Some(held) = view.mixer_held.as_mut() else {
        return;
    };
    for node in &mut held.graph.nodes {
        if let NodeData::Bus { name, meter, .. } = &mut node.data {
            *meter = panel.meter(name).into();
        }
    }
}

fn dsp_structure_hash(world: &World) -> Option<u64> {
    use regia_audio::dsp_graph::DspTarget;
    let panel = world.get_resource::<super::doc::DspGraphPanel>()?;
    let doc = panel.doc()?;
    let def = &doc.def;
    let mut hash = 0xcbf29ce484222325u64;
    fnv_feed(&mut hash, def.layout.view.as_str().as_bytes());
    for (key, at) in &def.layout.nodes {
        fnv_feed(&mut hash, key.as_bytes());
        fnv_feed(&mut hash, &at.x.to_le_bytes());
        fnv_feed(&mut hash, &at.y.to_le_bytes());
    }
    for modulator in &def.modulators {
        fnv_feed(&mut hash, modulator.name.as_bytes());
        let flags = u8::from(modulator.constant.is_some())
            | (u8::from(modulator.lfo.is_some()) << 1)
            | (u8::from(modulator.random.is_some()) << 2)
            | (u8::from(modulator.bus_meter.is_some()) << 3)
            | (u8::from(modulator.patch_param.is_some()) << 4)
            | (u8::from(modulator.game_param.is_some()) << 5);
        fnv_feed(&mut hash, &[flags]);
    }
    for modulation in &def.modulations {
        match &modulation.target {
            DspTarget::BusVolume { bus } => {
                fnv_feed(&mut hash, b"vol");
                fnv_feed(&mut hash, bus.as_bytes());
            }
            DspTarget::BusFilterCutoff { bus } => {
                fnv_feed(&mut hash, b"cut");
                fnv_feed(&mut hash, bus.as_bytes());
            }
            DspTarget::SendLevel { bus, send } => {
                fnv_feed(&mut hash, b"send");
                fnv_feed(&mut hash, bus.as_bytes());
                fnv_feed(&mut hash, send.as_bytes());
            }
            DspTarget::PatchParameter { patch, parameter } => {
                fnv_feed(&mut hash, b"param");
                fnv_feed(&mut hash, patch.as_bytes());
                fnv_feed(&mut hash, parameter.as_bytes());
            }
        }
        fnv_feed(&mut hash, modulation.from.as_bytes());
        fnv_feed(&mut hash, &modulation.amount.to_le_bytes());
        fnv_feed(&mut hash, &[u8::from(modulation.enabled)]);
        match &modulation.curve {
            None => fnv_feed(&mut hash, &[0]),
            Some(points) => {
                fnv_feed(&mut hash, &[1]);
                for &(x, y) in points {
                    fnv_feed(&mut hash, &x.to_le_bytes());
                    fnv_feed(&mut hash, &y.to_le_bytes());
                }
            }
        }
    }
    Some(hash)
}

fn refresh_patch_held(view: &mut DspCanvasView, world: &World) {
    let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
        view.patch_held = None;
        return;
    };
    let Some(source) = panel.canvas() else {
        view.patch_held = None;
        return;
    };
    let path = panel.view().map(|open| open.path.clone()).unwrap_or_default();
    let mut hash = hash_graph(source);
    fnv_feed(&mut hash, path.as_bytes());
    if let Some(doc) = world
        .get_resource::<super::doc::DspGraphPanel>()
        .and_then(|panel| panel.doc())
    {
        hash_patch_positions(&mut hash, &doc.def.layout, &path);
    }
    if view.patch_held.as_ref().is_some_and(|held| held.hash == hash) {
        return;
    }
    let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
        view.patch_held = None;
        return;
    };
    let Some(source) = panel.canvas() else {
        view.patch_held = None;
        return;
    };
    let mut graph = source.clone();
    if let Some(doc) = world
        .get_resource::<super::doc::DspGraphPanel>()
        .and_then(|panel| panel.doc())
    {
        super::canvas::place_patch_layers(&mut graph, &doc.def.layout, &path);
    }
    view.patch_held = Some(HeldGraph { hash, graph });
}

fn hash_patch_positions(hash: &mut u64, layout: &regia_audio::dsp_graph::DspGraphLayout, path: &str) {
    let suffix = ".audiopatch.ron";
    let asset = path.strip_prefix("assets/").unwrap_or(path);
    let Some(asset) = asset.get(..asset.len().saturating_sub(suffix.len())) else {
        return;
    };
    let Some(positions) = layout.patches.get(asset) else {
        fnv_feed(hash, &[0]);
        return;
    };
    fnv_feed(hash, &[1]);
    for (name, at) in positions {
        fnv_feed(hash, name.as_bytes());
        fnv_feed(hash, &at.x.to_le_bytes());
        fnv_feed(hash, &at.y.to_le_bytes());
    }
}

fn hash_graph(graph: &CanvasGraph) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for node in &graph.nodes {
        fnv_feed(&mut hash, node.key.as_bytes());
        match node.at {
            None => fnv_feed(&mut hash, &[0]),
            Some(at) => {
                fnv_feed(&mut hash, &[1]);
                fnv_feed(&mut hash, &at.x.to_le_bytes());
                fnv_feed(&mut hash, &at.y.to_le_bytes());
            }
        }
        hash_node_data(&mut hash, &node.data);
    }
    for wire in &graph.wires {
        fnv_feed(&mut hash, wire.from.as_bytes());
        fnv_feed(&mut hash, wire.to.as_bytes());
        hash_wire_data(&mut hash, &wire.data);
    }
    hash
}

fn hash_node_data(hash: &mut u64, data: &NodeData) {
    match data {
        NodeData::Bus {
            name,
            volume_db,
            muted,
            effects,
            meter: _,
        } => {
            fnv_feed(hash, b"bus");
            fnv_feed(hash, name.as_bytes());
            fnv_feed(hash, &volume_db.to_le_bytes());
            fnv_feed(hash, &[u8::from(*muted)]);
            hash_effects(hash, effects);
        }
        NodeData::SendBus { name, effects } => {
            fnv_feed(hash, b"sendbus");
            fnv_feed(hash, name.as_bytes());
            hash_effects(hash, effects);
        }
        NodeData::Effect {
            bus,
            send_bus,
            effect,
        } => {
            fnv_feed(hash, b"effect");
            fnv_feed(hash, bus.as_bytes());
            fnv_feed(hash, &[u8::from(*send_bus)]);
            hash_effect(hash, effect);
        }
        NodeData::MixerOutput => fnv_feed(hash, b"mixout"),
        NodeData::Modulator { name, source } => {
            fnv_feed(hash, b"mod");
            fnv_feed(hash, name.as_bytes());
            fnv_feed(hash, source.unwrap_or("").as_bytes());
        }
        NodeData::PatchTarget { patch, parameter } => {
            fnv_feed(hash, b"target");
            fnv_feed(hash, patch.as_bytes());
            fnv_feed(hash, parameter.as_bytes());
        }
        NodeData::PatchParameter {
            index,
            name,
            min,
            max,
            smoothing_secs,
        } => {
            fnv_feed(hash, b"pparam");
            fnv_feed(hash, &index.to_le_bytes());
            fnv_feed(hash, name.as_bytes());
            fnv_feed(hash, &min.to_le_bytes());
            fnv_feed(hash, &max.to_le_bytes());
            fnv_feed(hash, &smoothing_secs.to_le_bytes());
        }
        NodeData::PatchLayer {
            index,
            name,
            layer_kind,
            problem,
            volume_db,
        } => {
            fnv_feed(hash, b"layer");
            fnv_feed(hash, &index.to_le_bytes());
            fnv_feed(hash, name.as_bytes());
            fnv_feed(
                hash,
                layer_kind
                    .map(regia_audio::PatchLayerKind::as_str)
                    .unwrap_or("")
                    .as_bytes(),
            );
            fnv_feed(hash, problem.as_deref().unwrap_or("").as_bytes());
            fnv_feed(hash, &volume_db.to_le_bytes());
        }
        NodeData::PatchOutput { bus } => {
            fnv_feed(hash, b"pout");
            fnv_feed(hash, bus.as_bytes());
        }
    }
}

fn hash_effects(hash: &mut u64, effects: &[super::canvas::EffectSlot]) {
    for effect in effects {
        hash_effect(hash, effect);
    }
}

fn hash_effect(hash: &mut u64, effect: &super::canvas::EffectSlot) {
    fnv_feed(hash, &effect.slot.to_le_bytes());
    fnv_feed(hash, effect.effect_kind.as_bytes());
    fnv_feed(hash, &[u8::from(effect.bypassed)]);
}

fn hash_wire_data(hash: &mut u64, data: &super::canvas::WireData) {
    use super::canvas::WireData;
    match data {
        WireData::Signal => fnv_feed(hash, b"signal"),
        WireData::Send { bus, volume_db, tap } => {
            fnv_feed(hash, b"send");
            fnv_feed(hash, bus.as_bytes());
            fnv_feed(hash, &volume_db.to_le_bytes());
            fnv_feed(hash, crate::audio_mixer_panel::chain::tap_name(*tap).as_bytes());
        }
        WireData::Modulation {
            index,
            target,
            amount,
            enabled,
            curve,
        } => {
            fnv_feed(hash, b"modwire");
            fnv_feed(hash, &index.to_le_bytes());
            fnv_feed(hash, target.as_bytes());
            fnv_feed(hash, &amount.to_le_bytes());
            fnv_feed(hash, &[u8::from(*enabled)]);
            match curve {
                None => fnv_feed(hash, &[0]),
                Some(points) => {
                    fnv_feed(hash, &[1]);
                    for &(x, y) in points {
                        fnv_feed(hash, &x.to_le_bytes());
                        fnv_feed(hash, &y.to_le_bytes());
                    }
                }
            }
        }
        WireData::PatchCurve {
            curve_kind,
            index,
            points,
        } => {
            fnv_feed(hash, b"curve");
            fnv_feed(hash, curve_kind_name(*curve_kind).as_bytes());
            fnv_feed(hash, &index.to_le_bytes());
            for &(x, y) in points {
                fnv_feed(hash, &x.to_le_bytes());
                fnv_feed(hash, &y.to_le_bytes());
            }
        }
        WireData::PatchCrossfade => fnv_feed(hash, b"xfade"),
        WireData::PatchTrigger => fnv_feed(hash, b"trig"),
        WireData::PatchOutput => fnv_feed(hash, b"poutwire"),
    }
}

fn curve_kind_name(kind: super::canvas::CurveKind) -> &'static str {
    match kind {
        super::canvas::CurveKind::Volume => "volume",
        super::canvas::CurveKind::Pitch => "pitch",
        super::canvas::CurveKind::Filter => "filter",
    }
}

fn mixer_projection(world: &World) -> Option<CanvasGraph> {
    let def = world
        .get_resource::<super::doc::DspGraphPanel>()
        .and_then(|panel| panel.doc())
        .map(|doc| doc.def.clone())?;
    let (layout, meters) = mixer_layout(world);
    Some(super::canvas::mixer_graph(&layout, Some(&def), |name| {
        meters.get(name).copied().unwrap_or(BusMeterReading::SILENT)
    }))
}

fn mixer_layout(world: &World) -> (BusLayout, BTreeMap<String, BusMeterReading>) {
    if let Some(panel) = world.get_resource::<crate::audio_mixer_panel::AudioMixerPanel>() {
        let layout = panel.layout_now();
        if !layout.buses.is_empty() || !layout.send_buses.is_empty() {
            let mut meters = BTreeMap::new();
            for bus in &layout.buses {
                meters.insert(bus.name.clone(), panel.meter(&bus.name));
            }
            for bus in &layout.send_buses {
                meters.insert(bus.name.clone(), panel.meter(&bus.name));
            }
            return (layout, meters);
        }
    }
    (BusLayout::default_tree(), BTreeMap::new())
}

fn ui_scale(world: &World) -> f32 {
    let Some(prefs) = world.get_resource::<crate::editor_prefs::EditorPreferences>() else {
        return 1.0;
    };
    let value = prefs.float("appearance.ui_scale") as f32;
    if value.is_finite() && value > 0.0 {
        value
    } else {
        1.0
    }
}

fn meter_level(peak_db: f32) -> f32 {
    if !peak_db.is_finite() {
        0.0
    } else {
        ((peak_db + 60.0) / 60.0).clamp(0.0, 1.0)
    }
}

fn pins(data: &NodeData) -> (usize, usize) {
    match data {
        NodeData::Bus { .. }
        | NodeData::SendBus { .. }
        | NodeData::Effect { .. }
        | NodeData::PatchLayer { .. } => (1, 1),
        NodeData::Modulator { .. } | NodeData::PatchParameter { .. } => (0, 1),
        NodeData::PatchTarget { .. } | NodeData::PatchOutput { .. } | NodeData::MixerOutput => (1, 0),
    }
}

fn node_title(data: &NodeData, mix_output: &str) -> String {
    match data {
        NodeData::Bus { name, .. }
        | NodeData::SendBus { name, .. }
        | NodeData::Modulator { name, .. }
        | NodeData::PatchParameter { name, .. }
        | NodeData::PatchLayer { name, .. } => name.clone(),
        NodeData::Effect { effect, .. } => effect.effect_kind.to_owned(),
        NodeData::PatchTarget { parameter, .. } => parameter.clone(),
        NodeData::PatchOutput { bus } => bus.clone(),
        NodeData::MixerOutput => mix_output.to_owned(),
    }
}

fn shown_from(node: &CanvasNode, index: usize, mix_output: &str) -> ShownNode {
    let (inputs, outputs) = pins(&node.data);
    let meter = match &node.data {
        NodeData::Bus { meter, .. } => Some(meter_level(meter.peak_db)),
        _ => None,
    };
    let problem = matches!(&node.data, NodeData::PatchLayer { problem: Some(_), .. });
    ShownNode {
        title: node_title(&node.data, mix_output),
        index,
        inputs,
        outputs,
        meter,
        problem,
        authored: node.at,
    }
}

fn build_snarl(graph: &CanvasGraph, mix_output: &str) -> (Snarl<ShownNode>, Vec<(String, NodeId)>) {
    let mut snarl = Snarl::new();
    let mut ids = BTreeMap::new();
    let mut order = Vec::new();
    for (index, node) in graph.nodes.iter().enumerate() {
        let shown = shown_from(node, index, mix_output);
        let id = snarl.insert_node(egui::pos2(0.0, 0.0), shown);
        ids.insert(node.key.clone(), id);
        order.push((node.key.clone(), id));
    }
    for wire in &graph.wires {
        let (Some(from), Some(to)) = (ids.get(&wire.from).copied(), ids.get(&wire.to).copied()) else {
            continue;
        };
        let outputs = snarl.get_node(from).map(|node| node.outputs).unwrap_or(0);
        let inputs = snarl.get_node(to).map(|node| node.inputs).unwrap_or(0);
        if outputs == 0 || inputs == 0 {
            continue;
        }
        snarl.connect(
            OutPinId {
                node: from,
                output: 0,
            },
            egui_snarl::InPinId { node: to, input: 0 },
        );
    }
    (snarl, order)
}

fn refresh_nodes(
    snarl: &mut Snarl<ShownNode>,
    order: &[(String, NodeId)],
    graph: &CanvasGraph,
    mix_output: &str,
) {
    let fresh: BTreeMap<&str, (usize, &CanvasNode)> = graph
        .nodes
        .iter()
        .enumerate()
        .map(|(index, node)| (node.key.as_str(), (index, node)))
        .collect();
    for (key, id) in order {
        let Some((index, node)) = fresh.get(key.as_str()) else {
            continue;
        };
        let Some(slot) = snarl.get_node_mut(*id) else {
            continue;
        };
        let shown = shown_from(node, *index, mix_output);
        slot.title = shown.title;
        slot.meter = shown.meter;
        slot.problem = shown.problem;
        slot.authored = shown.authored;
    }
}

fn place(
    snarl: &mut Snarl<ShownNode>,
    order: &[(String, NodeId)],
    zoom: f32,
    pan: egui::Vec2,
    scale: f32,
    pending: Option<(&str, f32, f32)>,
) {
    let gain = scale * zoom;
    for (index, (key, id)) in order.iter().enumerate() {
        let Some(node) = snarl.get_node_info_mut(*id) else {
            continue;
        };
        let base = pending
            .filter(|(pending_key, _, _)| *pending_key == key)
            .map(|(_, x, y)| egui::pos2(x, y))
            .or_else(|| node.value.authored.map(|at| egui::pos2(at.x, at.y)))
            .unwrap_or(egui::pos2(index as f32 * CELL_X, index as f32 * CELL_Y));
        node.pos = egui::pos2(base.x * gain + pan.x, base.y * gain + pan.y);
    }
}

fn fingerprint(graph: &CanvasGraph) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    let mut feed = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    };
    for node in &graph.nodes {
        feed(node.key.as_bytes());
        let (x, y) = node
            .at
            .map(|at| (at.x.to_bits(), at.y.to_bits()))
            .unwrap_or((0, 0));
        feed(&x.to_le_bytes());
        feed(&y.to_le_bytes());
    }
    for wire in &graph.wires {
        feed(wire.from.as_bytes());
        feed(wire.to.as_bytes());
    }
    hash
}

/// Compares `disk` with the open DSP document. A clean change replaces memory. An unsaved edit
/// raises the conflict prompt. A parse failure leaves the document as it is.
pub(crate) fn note_dsp_disk(world: &mut World, disk: &[u8]) {
    let Some(panel) = world.get_resource::<super::doc::DspGraphPanel>() else {
        return;
    };
    let Some(doc) = panel.doc() else {
        return;
    };
    let baseline = doc.original.clone().unwrap_or_default();
    let dirty = doc.dirty();
    let class = classify(dirty, disk != baseline.as_bytes());
    match class {
        ReloadClass::Unchanged => {}
        ReloadClass::Silent => {
            let Ok(text) = std::str::from_utf8(disk) else {
                return;
            };
            let Ok(def) = AudioGraphDef::from_ron(text) else {
                return;
            };
            super::doc::install_clean(world, text, def);
            if let Some(mut view) = world.get_resource_mut::<DspCanvasView>() {
                view.dsp_conflict = false;
                view.dsp_disk.clear();
            }
        }
        ReloadClass::Conflict => {
            let mut view = world.get_resource_or_insert_with(DspCanvasView::default);
            view.dsp_conflict = true;
            view.dsp_disk = disk.to_vec();
        }
    }
}

/// Installs the stored disk copy of a DSP conflict as one undoable document replace.
/// The file itself is not written.
pub(crate) fn take_dsp_theirs(world: &mut World) {
    let Some(view) = world.get_resource::<DspCanvasView>() else {
        return;
    };
    if !view.dsp_conflict {
        return;
    }
    let disk = view.dsp_disk.clone();
    let Ok(text) = std::str::from_utf8(&disk) else {
        return;
    };
    let Ok(def) = AudioGraphDef::from_ron(text) else {
        return;
    };
    let _ = super::doc::replace_document(world, def.clone());
    super::doc::mark_saved_text(world, text, def);
    if let Some(mut view) = world.get_resource_mut::<DspCanvasView>() {
        view.dsp_conflict = false;
        view.dsp_disk.clear();
    }
}
