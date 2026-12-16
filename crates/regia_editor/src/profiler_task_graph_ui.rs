// SPDX-License-Identifier: MPL-2.0
//! Timeline tab drawing for one frame's task links (ADR-15124,
//! `docs/specs/83-prefab-profiler-volumes.md` § 4.6).
//!
//! The graph comes from [`crate::task_graph::build_task_graph`]. Toggles and the
//! selected row are view state: they are not an undo command and they do not
//! change the captured frame. Waits and core runs stay empty unless a caller
//! sets them; the frame profiler does not record either list.

use std::collections::{HashMap, HashSet};

use regia::telemetry::profile_capture::CaptureTimelineFrame;
use regia_ecs::prelude::*;

use crate::a11y_audit;
use crate::brand_motion;
use crate::canvas_keys;
use crate::task_graph::{
    CoreRun, DEFAULT_MAX_TASK_NODES, TaskGraph, TaskGraphInput, TaskId, TaskLink, TaskLinkKind, TaskWait,
    build_task_graph,
};
use crate::theme::{self, ThemeTokens};

/// Link rows built on one paint. Further rows stay in the scroll window.
pub const VISIBLE_LINK_ROWS: usize = 8;

/// Layer rows the canvas keeps on screen. Further layers scroll.
pub const VISIBLE_LAYER_ROWS: usize = 6;

/// Core rows and context-switch rows built on one paint.
pub const VISIBLE_CORE_ROWS: usize = 4;

const SHOW_CONTAINS: u8 = 0b0001;
const SHOW_FOLLOWS: u8 = 0b0010;
const SHOW_WAITS: u8 = 0b0100;
const CRITICAL_ONLY: u8 = 0b1000;

/// Which links the list draws. A bitmask, so the view is not a pile of flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TaskLinkFilter {
    mask: u8,
}

impl Default for TaskLinkFilter {
    fn default() -> Self {
        Self {
            mask: SHOW_CONTAINS | SHOW_FOLLOWS | SHOW_WAITS,
        }
    }
}

impl TaskLinkFilter {
    /// Whether links of `kind` are listed.
    #[must_use]
    pub fn shows_kind(self, kind: TaskLinkKind) -> bool {
        self.mask & kind_bit(kind) != 0
    }

    /// Shows or hides links of `kind`. Does not change the captured frame.
    pub fn set_kind(&mut self, kind: TaskLinkKind, show: bool) {
        if show {
            self.mask |= kind_bit(kind);
        } else {
            self.mask &= !kind_bit(kind);
        }
    }

    /// Whether the list keeps only links on the critical path.
    #[must_use]
    pub fn critical_only(self) -> bool {
        self.mask & CRITICAL_ONLY != 0
    }

    /// Keeps only critical-path links when `only` is set.
    pub fn set_critical_only(&mut self, only: bool) {
        if only {
            self.mask |= CRITICAL_ONLY;
        } else {
            self.mask &= !CRITICAL_ONLY;
        }
    }
}

fn kind_bit(kind: TaskLinkKind) -> u8 {
    match kind {
        TaskLinkKind::Contains => SHOW_CONTAINS,
        TaskLinkKind::Follows => SHOW_FOLLOWS,
        TaskLinkKind::Waits => SHOW_WAITS,
    }
}

/// View state for the Timeline task-link panel. Not an undo command.
#[derive(Resource, Debug, Default)]
pub struct TaskGraphUiState {
    /// Which links the list draws.
    pub filter: TaskLinkFilter,
    /// Index into the filtered link list, when a row is selected.
    pub selected_link: Option<usize>,
    /// Caller-supplied waits. The Timeline tab leaves this empty.
    pub waits: Vec<TaskWait>,
    /// Caller-supplied core runs. The Timeline tab leaves this empty.
    pub core_runs: Vec<CoreRun>,
    /// Filtered-list index of the link row that had keyboard focus last paint.
    focused_row: Option<usize>,
    /// Accessible-name id of that row. Arrow keys apply only while it still has focus.
    link_focus_id: Option<egui::Id>,
    /// The next paint scrolls the selected row into view, then clears this.
    scroll_selection: bool,
    /// Fingerprint of the frame, waits and core runs that `cached` was built from.
    /// `None` means the cache is empty, so a real fingerprint of zero still rebuilds once.
    fingerprint: Option<u64>,
    /// Last built graph.
    cached: TaskGraph,
}

/// Whether `link` passes `filter`.
#[must_use]
pub fn link_is_shown(link: &TaskLink, filter: &TaskLinkFilter) -> bool {
    if filter.critical_only() && !link.on_critical_path {
        return false;
    }
    filter.shows_kind(link.kind)
}

/// Spoken row for one link: kind, the two span names, and the critical-path mark.
#[must_use]
pub fn link_label(graph: &TaskGraph, link: &TaskLink) -> String {
    let kind = match link.kind {
        TaskLinkKind::Contains => tr!("ed-profiler-task-graph-ui-kind-contains", "contains"),
        TaskLinkKind::Follows => tr!("ed-profiler-task-graph-ui-kind-follows", "follows"),
        TaskLinkKind::Waits => tr!("ed-profiler-task-graph-ui-kind-waits", "waits"),
    };
    let mark = if link.on_critical_path {
        tr!("ed-profiler-task-graph-ui-critical-mark", ", critical path")
    } else {
        String::new()
    };
    tr!(
        "ed-profiler-task-graph-ui-link",
        "{ $kind } { $from } to { $to }{ $mark }",
        kind = kind,
        from = node_name(graph, link.from),
        to = node_name(graph, link.to),
        mark = mark,
    )
}

/// Rows a viewport of `viewport_height` shows at `offset`, plus one so a partial row is included.
///
/// This is the bound `ScrollArea::show_rows` uses (floor of the start, ceil of the end, plus one).
/// A non-positive or non-finite size yields an empty range.
#[must_use]
pub fn visible_row_range(
    offset: f32,
    row_height: f32,
    viewport_height: f32,
    len: usize,
) -> std::ops::Range<usize> {
    if row_height <= 0.0 || viewport_height <= 0.0 || len == 0 {
        return 0..0;
    }
    if !offset.is_finite() || !row_height.is_finite() || !viewport_height.is_finite() {
        return 0..0;
    }
    let start = (offset.max(0.0) / row_height).floor() as usize;
    let start = start.min(len);
    let rows = (viewport_height / row_height).ceil() as usize;
    let end = start.saturating_add(rows).saturating_add(1).min(len);
    start..end
}

/// Moves a link selection by one row.
///
/// An empty list stays `None`. No selection moves to the first row downward and the last row
/// upward. Down on the last row and Up on the first row stay put. An index past the end is not
/// a row (the list shrank under the selection), so the arrow starts as it would with nothing
/// selected: Up lands on the last row and Down on the first. Clamping that index and then
/// stepping would skip the last row on Up.
#[must_use]
pub fn step_link_selection(current: Option<usize>, len: usize, down: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    let Some(index) = current else {
        return Some(if down { 0 } else { len - 1 });
    };
    if index >= len {
        return Some(if down { 0 } else { len - 1 });
    }
    Some(if down {
        index.saturating_add(1).min(len - 1)
    } else {
        index.saturating_sub(1)
    })
}

/// Draws the task links, the critical path and the core schedule for `frame`.
///
/// The paint can exceed a tenth of a millisecond on a full frame, so it sits in one span.
/// Link, layer and switch rows outside the scroll window are not built.
pub fn show_task_links(ui: &mut egui::Ui, state: &mut TaskGraphUiState, frame: &CaptureTimelineFrame) {
    let _span = tracing::info_span!("profiler_task_graph_paint").entered();
    ensure_cache(state, frame);
    let shown = filtered_indexes(&state.cached, &state.filter);
    // Keep an index past the end until an arrow moves it. Dropping it on an earlier
    // paint would make Up step from the focused row and skip the last row. The focus
    // id stays so the arrow still applies after that row leaves the list.
    apply_link_keys(ui, state, shown.len());
    if state.focused_row.is_some_and(|index| index >= shown.len()) {
        state.focused_row = None;
    }
    ui.separator();
    ui.label(tr!(
        "ed-profiler-task-graph-ui-summary",
        "Task links, frame { $frame }, { $links } links",
        frame = frame.number,
        links = shown.len() as u64,
    ));
    if state.cached.cycle {
        ui.label(tr!(
            "ed-profiler-task-graph-ui-cycle",
            "A wait cycle has no critical path"
        ));
    }
    if state.cached.truncated {
        ui.label(tr!(
            "ed-profiler-task-graph-ui-truncated",
            "The frame was cut at the node cap"
        ));
    }
    show_toggles(ui, &mut state.filter);
    if shown.is_empty() {
        ui.label(tr!(
            "ed-profiler-task-graph-ui-none",
            "No task links in this frame"
        ));
        state.focused_row = None;
        state.link_focus_id = None;
        state.scroll_selection = false;
    } else {
        show_link_list(ui, state, &shown);
    }
    // Switches come before the canvas so Tab reaches the link rows and the switch rows first.
    show_cores(ui, &state.cached, frame.frame_ns);
    show_canvas(ui, &state.cached, &state.filter);
}

fn ensure_cache(state: &mut TaskGraphUiState, frame: &CaptureTimelineFrame) {
    // Filtering does not change the graph. A repaint rebuilds only when the frame,
    // the waits or the core runs change. The walk is inside `profiler_task_graph_paint`.
    let key = fingerprint(frame, &state.waits, &state.core_runs);
    if state.fingerprint == Some(key) {
        return;
    }
    state.cached = build_task_graph(&TaskGraphInput {
        frame,
        waits: &state.waits,
        core_runs: &state.core_runs,
        max_nodes: DEFAULT_MAX_TASK_NODES,
    });
    state.fingerprint = Some(key);
}

fn filtered_indexes(graph: &TaskGraph, filter: &TaskLinkFilter) -> Vec<usize> {
    graph
        .links
        .iter()
        .enumerate()
        .filter(|(_, link)| link_is_shown(link, filter))
        .map(|(index, _)| index)
        .collect()
}

fn apply_link_keys(ui: &mut egui::Ui, state: &mut TaskGraphUiState, len: usize) {
    let focused = state
        .link_focus_id
        .is_some_and(|id| ui.memory(|memory| memory.has_focus(id)));
    if !focused {
        return;
    }
    // egui may run this pass twice. Commit the step once, on the first pass.
    if !canvas_keys::first_in_this_frame(ui, egui::Id::new("profiler_task_link_keys")) {
        return;
    }
    let (up, down) = ui.input_mut(|input| {
        let up = input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp);
        let down = input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown);
        (up, down)
    });
    if up == down {
        return;
    }
    // A focused row with no selection is the origin, so the first ArrowDown leaves that row.
    let origin = state.selected_link.or(state.focused_row);
    state.selected_link = step_link_selection(origin, len, down);
    state.scroll_selection = true;
}

fn show_toggles(ui: &mut egui::Ui, filter: &mut TaskLinkFilter) {
    ui.horizontal_wrapped(|ui| {
        kind_toggle(
            ui,
            filter,
            TaskLinkKind::Contains,
            &tr!("ed-profiler-task-graph-ui-show-contains", "Show contains"),
        );
        kind_toggle(
            ui,
            filter,
            TaskLinkKind::Follows,
            &tr!("ed-profiler-task-graph-ui-show-follows", "Show follows"),
        );
        kind_toggle(
            ui,
            filter,
            TaskLinkKind::Waits,
            &tr!("ed-profiler-task-graph-ui-show-waits", "Show waits"),
        );
        let mut only = filter.critical_only();
        let response = ui.checkbox(
            &mut only,
            tr!("ed-profiler-task-graph-ui-critical-only", "Critical path only"),
        );
        if response.changed() && canvas_keys::first_in_this_frame(ui, response.id) {
            filter.set_critical_only(only);
        }
    });
}

fn kind_toggle(ui: &mut egui::Ui, filter: &mut TaskLinkFilter, kind: TaskLinkKind, label: &str) {
    let mut on = filter.shows_kind(kind);
    let response = ui.checkbox(&mut on, label);
    // The same click is delivered again when egui discards a pass. Write it once.
    if response.changed() && canvas_keys::first_in_this_frame(ui, response.id) {
        filter.set_kind(kind, on);
    }
}

fn show_link_list(ui: &mut egui::Ui, state: &mut TaskGraphUiState, shown: &[usize]) {
    let row_h = ui.spacing().interact_size.y;
    let scroll_to = state.scroll_selection;
    let selected = state.selected_link;
    state.scroll_selection = false;
    let mut area = egui::ScrollArea::vertical()
        .id_salt("profiler_task_links")
        .max_height(row_h * VISIBLE_LINK_ROWS as f32)
        .auto_shrink([false, true])
        .animated(false);
    if scroll_to && let Some(index) = selected {
        area = area.vertical_scroll_offset(index as f32 * row_h);
    }
    let tokens = theme::ui_tokens(ui.ctx());
    let graph = &state.cached;
    let mut clicked: Option<usize> = None;
    let mut focused: Option<(usize, egui::Id)> = None;
    // Only this window allocates rows. The index list can be thousands of links long.
    let _ = area.show_rows(ui, row_h, shown.len(), |ui, range| {
        for index in range {
            let Some(link_index) = shown.get(index).copied() else {
                continue;
            };
            let Some(link) = graph.links.get(link_index).copied() else {
                continue;
            };
            let label = link_label(graph, &link);
            let on = selected == Some(index);
            let button =
                egui::Button::selectable(on, egui::RichText::new(&label).color(link_color(&tokens, &link)));
            let response = ui.add_sized([ui.available_width(), row_h], button);
            let response = a11y_audit::name(response, egui::WidgetType::Button, &label);
            if response.clicked() {
                clicked = Some(index);
            }
            if scroll_to && on {
                response.request_focus();
            }
            if response.has_focus() || (scroll_to && on) {
                focused = Some((index, response.id));
            }
        }
    });
    if let Some(index) = clicked
        && canvas_keys::first_in_this_frame(ui, egui::Id::new("profiler_task_link_click"))
    {
        state.selected_link = Some(index);
    }
    state.focused_row = focused.map(|(index, _)| index);
    state.link_focus_id = focused.map(|(_, id)| id);
}

fn show_canvas(ui: &mut egui::Ui, graph: &TaskGraph, filter: &TaskLinkFilter) {
    if graph.nodes.is_empty() {
        return;
    }
    let tokens = theme::ui_tokens(ui.ctx());
    let row_h = ui.spacing().interact_size.y;
    let col_w = ui.spacing().interact_size.x * 3.0;
    if row_h <= 0.0 || col_w <= 0.0 {
        return;
    }
    let max_layer = graph.nodes.iter().map(|node| node.layer).max().unwrap_or(0);
    let max_order = graph.nodes.iter().map(|node| node.order).max().unwrap_or(0);
    let layers = max_layer.saturating_add(1);
    let columns = max_order.saturating_add(1);
    let content = egui::vec2(columns as f32 * col_w, layers as f32 * row_h);
    let visible_layers = (layers as usize).min(VISIBLE_LAYER_ROWS);
    let canvas_label = tr!(
        "ed-profiler-task-graph-ui-canvas",
        "Task link graph, { $links } links",
        links = graph.links.len() as u64,
    );
    egui::ScrollArea::both()
        .id_salt("profiler_task_layers")
        .max_height(row_h * visible_layers as f32)
        .auto_shrink([false, true])
        .animated(false)
        .show(ui, |ui| {
            let (response, painter) = ui.allocate_painter(content, egui::Sense::focusable_noninteractive());
            canvas_keys::name_canvas(ui.ctx(), response.id, &canvas_label);
            painter.rect_filled(response.rect, 0.0, tokens.panel);
            let clip = painter.clip_rect();
            // Nodes outside the clip are not drawn, including when the frame is past 64 nodes.
            let mut pos: HashMap<TaskId, egui::Rect> = HashMap::new();
            let critical: HashSet<TaskId> = graph.critical_path.iter().copied().collect();
            for node in &graph.nodes {
                let origin =
                    response.rect.min + egui::vec2(node.order as f32 * col_w, node.layer as f32 * row_h);
                let rect = egui::Rect::from_min_size(origin, egui::vec2(col_w, row_h));
                if !rect.intersects(clip) {
                    continue;
                }
                pos.insert(node.id, rect);
                let color = if critical.contains(&node.id) {
                    tokens.accents.active
                } else {
                    tokens.text
                };
                painter.text(
                    rect.left_top(),
                    egui::Align2::LEFT_TOP,
                    &node.name,
                    egui::FontId::monospace(brand_motion::MIN_TEXT_POINTS),
                    color,
                );
            }
            for link in graph.links.iter().filter(|link| link_is_shown(link, filter)) {
                let (Some(from), Some(to)) = (pos.get(&link.from), pos.get(&link.to)) else {
                    continue;
                };
                painter.line_segment(
                    [from.center(), to.center()],
                    egui::Stroke::new(canvas_keys::FOCUS_RING_WIDTH, link_color(&tokens, link)),
                );
            }
        });
}

fn show_cores(ui: &mut egui::Ui, graph: &TaskGraph, frame_ns: u64) {
    if !graph.schedule_recorded {
        ui.label(tr!(
            "ed-profiler-task-graph-ui-no-schedule",
            "No core schedule for this frame"
        ));
        return;
    }
    ui.label(tr!("ed-profiler-task-graph-ui-cores", "Per-core schedule"));
    let mut cores: Vec<u16> = graph
        .switches
        .iter()
        .map(|switch| switch.core)
        .chain(graph.nodes.iter().filter_map(|node| node.core))
        .collect();
    cores.sort_unstable();
    cores.dedup();
    let row_h = ui.spacing().interact_size.y;
    let tokens = theme::ui_tokens(ui.ctx());
    let span = frame_ns.max(1) as f32;
    if !cores.is_empty() {
        let _ = egui::ScrollArea::vertical()
            .id_salt("profiler_task_cores")
            .max_height(row_h * VISIBLE_CORE_ROWS as f32)
            .auto_shrink([false, true])
            .animated(false)
            .show_rows(ui, row_h, cores.len(), |ui, range| {
                for index in range {
                    let Some(core) = cores.get(index).copied() else {
                        continue;
                    };
                    // One widget of `row_h`. The switch marks are painted on its rect.
                    let response = ui.add_sized(
                        [ui.available_width(), row_h],
                        egui::Label::new(tr!(
                            "ed-profiler-task-graph-ui-core",
                            "core { $core }",
                            core = core
                        )),
                    );
                    let painter = ui.painter();
                    for switch in graph.switches.iter().filter(|switch| switch.core == core) {
                        let t = (switch.at_ns as f32 / span).clamp(0.0, 1.0);
                        let x = response.rect.left() + response.rect.width() * t;
                        painter.line_segment(
                            [
                                egui::pos2(x, response.rect.top()),
                                egui::pos2(x, response.rect.bottom()),
                            ],
                            egui::Stroke::new(canvas_keys::FOCUS_RING_WIDTH, tokens.accents.alert),
                        );
                    }
                }
            });
    }
    if graph.switches.is_empty() {
        return;
    }
    let _ = egui::ScrollArea::vertical()
        .id_salt("profiler_task_switches")
        .max_height(row_h * VISIBLE_CORE_ROWS as f32)
        .auto_shrink([false, true])
        .animated(false)
        .show_rows(ui, row_h, graph.switches.len(), |ui, range| {
            for index in range {
                let Some(switch) = graph.switches.get(index).copied() else {
                    continue;
                };
                let label = tr!(
                    "ed-profiler-task-graph-ui-switch",
                    "context switch on core { $core }, thread { $from } to thread { $to }",
                    core = switch.core,
                    from = switch.from_thread,
                    to = switch.to_thread,
                );
                let button =
                    egui::Button::new(egui::RichText::new(&label).color(tokens.text)).fill(tokens.well);
                let response = ui.add_sized([ui.available_width(), row_h], button);
                let _ = a11y_audit::name(response, egui::WidgetType::Button, &label);
            }
        });
}

fn link_color(tokens: &ThemeTokens, link: &TaskLink) -> egui::Color32 {
    if link.on_critical_path {
        tokens.accents.active
    } else {
        match link.kind {
            TaskLinkKind::Contains => tokens.muted,
            TaskLinkKind::Follows => tokens.widgets.link,
            TaskLinkKind::Waits => tokens.accents.select,
        }
    }
}

fn node_name(graph: &TaskGraph, id: TaskId) -> String {
    graph
        .nodes
        .iter()
        .find(|node| node.id == id)
        .map(|node| node.name.clone())
        .unwrap_or_default()
}

fn fingerprint(frame: &CaptureTimelineFrame, waits: &[TaskWait], runs: &[CoreRun]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    mix_u64(&mut hash, frame.number);
    mix_u64(&mut hash, frame.frame_ns);
    mix_u64(&mut hash, frame.dropped);
    mix_u64(&mut hash, frame.threads.len() as u64);
    for thread in &frame.threads {
        mix_u64(&mut hash, u64::from(thread.index));
        mix(&mut hash, thread.name.as_bytes());
        mix_u64(&mut hash, thread.spans.len() as u64);
        for span in &thread.spans {
            // Names are part of the key so a renamed span cannot keep a stale label.
            mix(&mut hash, span.name.as_bytes());
            mix_u64(&mut hash, span.start_ns);
            mix_u64(&mut hash, span.end_ns);
            mix_u64(&mut hash, u64::from(span.depth));
        }
    }
    mix_u64(&mut hash, waits.len() as u64);
    for wait in waits {
        mix_u64(&mut hash, u64::from(wait.predecessor.thread));
        mix_u64(&mut hash, u64::from(wait.predecessor.span));
        mix_u64(&mut hash, u64::from(wait.successor.thread));
        mix_u64(&mut hash, u64::from(wait.successor.span));
    }
    mix_u64(&mut hash, runs.len() as u64);
    for run in runs {
        mix_u64(&mut hash, u64::from(run.core));
        mix_u64(&mut hash, u64::from(run.thread));
        mix_u64(&mut hash, run.start_ns);
        mix_u64(&mut hash, run.end_ns);
    }
    hash
}

fn mix(hash: &mut u64, bytes: &[u8]) {
    for byte in bytes {
        *hash ^= u64::from(*byte);
        *hash = hash.wrapping_mul(0x100_0000_01b3);
    }
}

fn mix_u64(hash: &mut u64, value: u64) {
    mix(hash, &value.to_le_bytes());
}
