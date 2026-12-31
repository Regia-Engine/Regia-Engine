// SPDX-License-Identifier: MPL-2.0
//! Profiler Timeline range tools (ADR-15101): the frame strip, the virtualized range timer
//! table, and span search. Aggregation stays in `regia_telemetry::range_analysis`, so the
//! widgets and `editor.profiler_range_table` / `editor.profiler_find` / `editor.profiler_select`
//! show the same rows. Range, zoom, search, and highlight are view state and stay off the
//! undo stack.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use egui_extras::{Column, TableBuilder};
use regia::telemetry::call_tree::{CallTreeNode, compute_call_trees};
use regia::telemetry::profile_capture::TimelineStrip;
use regia::telemetry::range_analysis::{
    JumpKind, RangeAggregationMode, RangeGroupMode, RangeSortColumn, RangeTableRow, SearchDirection,
    format_rows_tsv, strip_extent_ns,
};

use crate::agent_parity::{
    self, EditorAction, action_button, action_button_text, action_enabled, action_selectable, action_toggle,
};
use crate::profiler_range::{
    DepthClamp, ProfilerRangeState, SpanColorMode, SpanVisualState, StripMarkerKind, duration_log_scale,
    frame_range_in_view, frame_span_in_view, range_request_hash, span_name_palette_index,
};
use crate::theme::ThemeTokens;
use crate::trace_timeline::TimelineView;

/// Height of the frame strip, points.
pub const FRAME_STRIP_HEIGHT: f32 = 32.0;

/// Maximum height of the virtualized range table, points.
pub const RANGE_TABLE_HEIGHT: f32 = 96.0;

/// View changes the Timeline tab should apply after the range tools run.
/// Applying [`Self::frame_view`] clears auto-fit so a later repaint does not snap back.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TimelineUiEffect {
    /// A timeline zoom and pan that frames a jump or a followed selection.
    pub frame_view: Option<TimelineView>,
}

/// Draws the range toolbar, search, frame strip, and range table.
///
/// `source` is the layout cache key (`edit`, `pie`, `process`, `remote`, or `capture`).
/// The returned effect is empty unless the user jumped to an instance or followed a new range.
pub fn show_range_tools(
    ui: &mut egui::Ui,
    state: &mut ProfilerRangeState,
    strip: &TimelineStrip,
    source: &str,
) -> TimelineUiEffect {
    let panel = ui.max_rect();
    let _span = tracing::info_span!("profiler_timeline_range_ui").entered();
    let (find_next, find_prev, focus_search, escape) = ui.input_mut(|input| {
        let find_prev = input.consume_key(egui::Modifiers::SHIFT, egui::Key::F3);
        let find_next = input.consume_key(egui::Modifiers::NONE, egui::Key::F3);
        let focus_search = input.consume_key(egui::Modifiers::COMMAND, egui::Key::F);
        let escape = input.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
        (find_next, find_prev, focus_search, escape)
    });
    refresh_table(state, strip, source);
    let mut effect = TimelineUiEffect::default();
    show_toolbar(ui, state, strip, source);
    let (enter_next, enter_prev) = show_search_fields(ui, state, focus_search);
    let search_id = ui.make_persistent_id("profiler_search_query");
    if escape {
        if ui.memory(|mem| mem.has_focus(search_id)) {
            state.search.query.clear();
        } else {
            state.clear_range();
        }
    }
    sync_search_if_needed(ui, state, strip);
    if action_button(ui, &agent_parity::PROFILER_SEARCH_PREV).clicked() || find_prev || enter_prev {
        let _ = state.step_find(SearchDirection::Prev);
    }
    if action_button(ui, &agent_parity::PROFILER_SEARCH_NEXT).clicked() || find_next || enter_next {
        let _ = state.step_find(SearchDirection::Next);
    }
    show_match_label(ui, state);
    let mut range_changed = show_frame_strip(ui, state, strip, &mut effect);
    if show_marker_buttons(ui, state, strip) {
        range_changed = true;
    }
    if range_changed {
        sync_search_if_needed(ui, state, strip);
    }
    show_table(ui, state);
    show_call_trees(ui, state, strip);
    show_row_actions(ui, state, strip, &mut effect);
    show_status(ui, state);
    refresh_table(state, strip, source);
    if crate::profiler_csv::export_shortcut(ui, panel) {
        state.export_table = true;
    }
    effect
}

/// Color inputs for one timeline bar, besides the theme and the span name.
#[derive(Clone, Copy, Debug)]
pub struct BarPaint {
    /// Name or duration coloring.
    pub mode: SpanColorMode,
    /// Selection, highlight, search, or dimming drawn on top of the base color.
    pub visual: SpanVisualState,
    /// Inclusive duration of this bar, milliseconds.
    pub duration_ms: f64,
    /// Instances merged into this bar. More than one uses a single categorical color.
    pub count: u32,
    /// Shortest bar in the strip, milliseconds. Used by duration coloring.
    pub min_ms: f64,
    /// Longest bar in the strip, milliseconds. Used by duration coloring.
    pub max_ms: f64,
}

/// Fill of one timeline bar from theme tokens.
///
/// A merged bar (`count > 1`) uses categorical slot 7. Otherwise the color follows `mode`.
/// Selection, highlight, search, and dimming are mixes on top of that fill.
#[must_use]
pub fn bar_fill(tokens: &ThemeTokens, name: &str, paint: BarPaint) -> egui::Color32 {
    let base = if paint.count > 1 {
        tokens.data_kinds[7]
    } else {
        match paint.mode {
            SpanColorMode::ByDuration => {
                let t = duration_log_scale(paint.duration_ms, paint.min_ms, paint.max_ms);
                mix_color(tokens.data_kinds[0], tokens.data_kinds[3], t)
            }
            SpanColorMode::ByName => {
                tokens.data_kinds[span_name_palette_index(name, tokens.data_kinds.len())]
            }
        }
    };
    match paint.visual {
        SpanVisualState::Normal => base,
        SpanVisualState::Selected => mix_color(base, tokens.accents.select, 0.55),
        SpanVisualState::Highlighted => mix_color(base, tokens.accents.active, 0.55),
        SpanVisualState::SearchMatch => mix_color(base, tokens.accents.ok, 0.45),
        SpanVisualState::Dimmed => base.gamma_multiply(0.35),
    }
}

/// Nanoseconds on a strip of `extent_ns` at a point `x` across `width`.
#[must_use]
pub(crate) fn ns_at_x(extent_ns: u64, width: f32, x: f32) -> u64 {
    if width <= 0.0 || extent_ns == 0 {
        return 0;
    }
    let t = (x / width).clamp(0.0, 1.0);
    (f64::from(t) * extent_ns as f64).round().min(u64::MAX as f64) as u64
}

/// Point position of `ns` across `width` on a strip of `extent_ns`.
#[must_use]
pub(crate) fn x_at_ns(extent_ns: u64, width: f32, ns: u64) -> f32 {
    if extent_ns == 0 {
        return 0.0;
    }
    (ns.min(extent_ns) as f64 / extent_ns as f64 * f64::from(width.max(0.0))) as f32
}

fn mix_color(from: egui::Color32, to: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    let a = from.to_array();
    let b = to.to_array();
    let channel = |index: usize| {
        let start = f32::from(a[index]);
        let end = f32::from(b[index]);
        start.mul_add(1.0 - t, end * t).round().clamp(0.0, 255.0) as u8
    };
    egui::Color32::from_rgba_unmultiplied(channel(0), channel(1), channel(2), channel(3))
}

fn refresh_table(state: &mut ProfilerRangeState, strip: &TimelineStrip, source: &str) {
    state.worker.poll();
    let hash = range_request_hash(
        source,
        strip,
        state.selected_range,
        state.range_clipped,
        &state.table_options,
    );
    if state.worker.has_hash(hash) {
        return;
    }
    // The panel's retained strip is the same allocation. Share it instead of cloning every span.
    let shared = state.retained_strip_if_same(strip);
    state.worker.request(
        hash,
        shared.unwrap_or_else(|| Arc::new(strip.clone())),
        state.selected_range,
        state.range_clipped,
        state.table_options.clone(),
    );
}

/// What the shown matches were searched for: the query and the strip it ran over.
fn search_stamp(state: &ProfilerRangeState, strip: &TimelineStrip) -> u64 {
    let mut hasher = DefaultHasher::new();
    for frame in &strip.frames {
        (frame.number, frame.start_ns, frame.span_ns).hash(&mut hasher);
    }
    for thread in &strip.combined.threads {
        (&thread.name, thread.spans.len()).hash(&mut hasher);
    }
    state.search.query.hash(&mut hasher);
    state.search.exact.hash(&mut hasher);
    state.search.case_sensitive.hash(&mut hasher);
    state.search.thread.hash(&mut hasher);
    state.search.min_ms.map(f64::to_bits).hash(&mut hasher);
    state.search.max_ms.map(f64::to_bits).hash(&mut hasher);
    state
        .search
        .range
        .map(|r| (r.start_ns, r.end_ns))
        .hash(&mut hasher);
    state.search_inside_range.hash(&mut hasher);
    state
        .selected_range
        .map(|r| (r.start_ns, r.end_ns))
        .hash(&mut hasher);
    hasher.finish()
}

fn sync_search_if_needed(ui: &egui::Ui, state: &mut ProfilerRangeState, strip: &TimelineStrip) {
    let stamp = search_stamp(state, strip);
    let id = ui.make_persistent_id("profiler_search_stamp");
    let previous = ui.ctx().data(|data| data.get_temp::<u64>(id));
    if previous == Some(stamp) {
        return;
    }
    state.sync_search(strip);
    ui.ctx().data_mut(|data| data.insert_temp(id, stamp));
}

fn show_toolbar(ui: &mut egui::Ui, state: &mut ProfilerRangeState, strip: &TimelineStrip, source: &str) {
    ui.horizontal_wrapped(|ui| {
        pick(
            ui,
            &mut state.depth_clamp,
            DepthClamp::Compact,
            &agent_parity::PROFILER_DEPTH_COMPACT,
        );
        pick(
            ui,
            &mut state.depth_clamp,
            DepthClamp::Normal,
            &agent_parity::PROFILER_DEPTH_NORMAL,
        );
        pick(
            ui,
            &mut state.depth_clamp,
            DepthClamp::Full,
            &agent_parity::PROFILER_DEPTH_FULL,
        );
        pick(
            ui,
            &mut state.color_mode,
            SpanColorMode::ByName,
            &agent_parity::PROFILER_COLOR_NAME,
        );
        pick(
            ui,
            &mut state.color_mode,
            SpanColorMode::ByDuration,
            &agent_parity::PROFILER_COLOR_DURATION,
        );
        let _ = action_toggle(ui, &agent_parity::PROFILER_RANGE_AUTO_FIT, &mut state.auto_fit);
        let _ = action_toggle(
            ui,
            &agent_parity::PROFILER_RANGE_FOLLOW,
            &mut state.follow_selection,
        );
        if action_button(ui, &agent_parity::PROFILER_RANGE_CLEAR).clicked() {
            state.clear_range();
        }
        if action_button(ui, &agent_parity::PROFILER_RANGE_CLEAR_ISOLATION).clicked() {
            state.isolated_span = None;
        }
        pick(
            ui,
            &mut state.table_options.mode,
            RangeAggregationMode::PerInstance,
            &agent_parity::PROFILER_MODE_INSTANCE,
        );
        pick(
            ui,
            &mut state.table_options.mode,
            RangeAggregationMode::PerFrame,
            &agent_parity::PROFILER_MODE_FRAME,
        );
        let _ = action_toggle(
            ui,
            &agent_parity::PROFILER_INCLUDE_EMPTY,
            &mut state.table_options.include_empty_frames,
        );
        let _ = action_toggle(
            ui,
            &agent_parity::PROFILER_CLIP_RANGE,
            &mut state.table_options.clip_to_range,
        );
        pick(
            ui,
            &mut state.table_options.group,
            RangeGroupMode::Flat,
            &agent_parity::PROFILER_GROUP_FLAT,
        );
        pick(
            ui,
            &mut state.table_options.group,
            RangeGroupMode::Thread,
            &agent_parity::PROFILER_GROUP_THREAD,
        );
        pick(
            ui,
            &mut state.table_options.group,
            RangeGroupMode::Category,
            &agent_parity::PROFILER_GROUP_CATEGORY,
        );
        pick(
            ui,
            &mut state.table_options.group,
            RangeGroupMode::CountDecade,
            &agent_parity::PROFILER_GROUP_DECADE,
        );
        if action_button(ui, &agent_parity::PROFILER_COPY_TSV).clicked() {
            let hash = range_request_hash(
                source,
                strip,
                state.selected_range,
                state.range_clipped,
                &state.table_options,
            );
            let owned = if state.worker.has_hash(hash) {
                state.worker.latest_arc()
            } else {
                None
            };
            let text = if let Some(table) = owned {
                format_rows_tsv(&table.rows)
            } else {
                let table = regia::telemetry::range_analysis::compute_range_table(
                    strip,
                    state.selected_range,
                    state.range_clipped,
                    &state.table_options,
                );
                format_rows_tsv(&table.rows)
            };
            ui.ctx().copy_text(text);
        }
        let export_csv = action_button(ui, &agent_parity::PROFILER_EXPORT_CSV)
            .on_hover_text(crate::profiler_csv::table_hover());
        if export_csv.clicked() {
            state.export_table = true;
        }
        let export_spans = action_button(ui, &agent_parity::PROFILER_EXPORT_SPANS)
            .on_hover_text(crate::profiler_csv::spans_hover());
        if export_spans.clicked() {
            state.export_spans = true;
        }
        if let Some(rows) = state.export_confirm_rows {
            ui.label(crate::profiler_csv::estimate_text(
                rows,
                state.export_confirm_bytes,
            ));
            if action_button(ui, &agent_parity::PROFILER_EXPORT_CONFIRM).clicked() {
                state.export_confirmed = true;
                if state.export_confirm_spans {
                    state.export_spans = true;
                } else {
                    state.export_table = true;
                }
            }
        }
        if !state.export_status.is_empty() {
            ui.label(&state.export_status);
        }
    });
}

fn pick<T: Copy + PartialEq>(ui: &mut egui::Ui, current: &mut T, value: T, action: &EditorAction) {
    let label = action.label_text();
    if action_selectable(ui, action, &label, *current == value).clicked() {
        *current = value;
    }
}

/// Search fields. Returns `(enter_steps_next, enter_steps_previous)` from the query field.
fn show_search_fields(ui: &mut egui::Ui, state: &mut ProfilerRangeState, focus_search: bool) -> (bool, bool) {
    let search_id = ui.make_persistent_id("profiler_search_query");
    if focus_search {
        ui.memory_mut(|mem| mem.request_focus(search_id));
    }
    let mut enter_next = false;
    let mut enter_prev = false;
    ui.horizontal_wrapped(|ui| {
        let search_edit = crate::controls::floor_singleline(ui, &mut state.search.query).id(search_id);
        let search_resp =
            ui.add(search_edit.hint_text(tr!("ed-profiler-timeline-ui-search-hint", "Find spans")));
        name_widget(
            ui,
            search_resp.id,
            &tr!("ed-profiler-timeline-ui-search-hint", "Find spans"),
        );
        let shift_enter = ui.input(|input| input.key_pressed(egui::Key::Enter) && input.modifiers.shift);
        let plain_enter = ui.input(|input| input.key_pressed(egui::Key::Enter) && !input.modifiers.shift);
        if search_resp.lost_focus() && shift_enter {
            enter_prev = true;
        } else if search_resp.lost_focus() && plain_enter {
            enter_next = true;
        }

        let mut filter = state.table_options.filter.clone().unwrap_or_default();
        let filter_edit = crate::controls::floor_singleline(ui, &mut filter)
            .id(ui.make_persistent_id("profiler_row_filter"));
        let filter_resp = ui.add(filter_edit.hint_text(tr!("ed-profiler-timeline-ui-filter", "Filter rows")));
        name_widget(
            ui,
            filter_resp.id,
            &tr!("ed-profiler-timeline-ui-filter", "Filter rows"),
        );
        if filter_resp.changed() {
            state.table_options.filter = (!filter.is_empty()).then_some(filter);
        }

        let mut thread_filter = state.search.thread.clone().unwrap_or_default();
        let thread_edit = crate::controls::floor_singleline(ui, &mut thread_filter)
            .id(ui.make_persistent_id("profiler_search_thread"));
        let thread_resp = ui.add(thread_edit.hint_text(tr!("ed-profiler-timeline-ui-thread", "Thread")));
        name_widget(
            ui,
            thread_resp.id,
            &tr!("ed-profiler-timeline-ui-thread", "Thread"),
        );
        if thread_resp.changed() {
            state.search.thread = (!thread_filter.is_empty()).then_some(thread_filter);
        }

        // A zero bound means the filter is unset. A real 0 ms bound is not representable here.
        let mut min_ms = state.search.min_ms.unwrap_or(0.0);
        let min_drag = egui::DragValue::new(&mut min_ms).speed(0.1).range(0.0..=1.0e6);
        let min_resp = ui.add(min_drag);
        name_widget(
            ui,
            min_resp.id,
            &tr!("ed-profiler-timeline-ui-min-ms", "Minimum ms"),
        );
        if min_resp.changed() {
            state.search.min_ms = (min_ms > 0.0).then_some(min_ms);
        }

        let mut max_ms = state.search.max_ms.unwrap_or(0.0);
        let max_drag = egui::DragValue::new(&mut max_ms).speed(0.1).range(0.0..=1.0e6);
        let max_resp = ui.add(max_drag);
        name_widget(
            ui,
            max_resp.id,
            &tr!("ed-profiler-timeline-ui-max-ms", "Maximum ms"),
        );
        if max_resp.changed() {
            state.search.max_ms = (max_ms > 0.0).then_some(max_ms);
        }

        let _ = action_toggle(ui, &agent_parity::PROFILER_SEARCH_EXACT, &mut state.search.exact);
        let _ = action_toggle(
            ui,
            &agent_parity::PROFILER_SEARCH_CASE,
            &mut state.search.case_sensitive,
        );
        let _ = action_toggle(
            ui,
            &agent_parity::PROFILER_SEARCH_IN_RANGE,
            &mut state.search_inside_range,
        );
        let _ = action_toggle(ui, &agent_parity::PROFILER_SEARCH_WRAP, &mut state.search_wrap);
    });
    (enter_next, enter_prev)
}

fn name_widget(ui: &egui::Ui, id: egui::Id, label: &str) {
    ui.ctx().accesskit_node_builder(id, |node| {
        node.set_label(label);
    });
}

fn show_match_label(ui: &mut egui::Ui, state: &ProfilerRangeState) {
    let total = state.search_matches.len();
    let shown = match state.search_index {
        Some(index) if index < total => index + 1,
        _ => 0,
    };
    ui.label(tr!(
        "ed-profiler-timeline-ui-match-count",
        "{ $k } of { $n }",
        k = shown,
        n = total
    ));
}

fn show_frame_strip(
    ui: &mut egui::Ui,
    state: &mut ProfilerRangeState,
    strip: &TimelineStrip,
    effect: &mut TimelineUiEffect,
) -> bool {
    let _paint = tracing::info_span!("profiler_timeline_range_paint").entered();
    let width = ui.available_width().max(100.0);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, FRAME_STRIP_HEIGHT),
        egui::Sense::click_and_drag(),
    );
    let label = tr!(
        "ed-profiler-timeline-ui-strip",
        "Frame strip, { $frames } frames",
        frames = strip.frames.len()
    );
    crate::canvas_keys::name_canvas(ui.ctx(), response.id, &label);
    let extent = strip_extent_ns(strip);
    let tokens = crate::theme::ui_tokens(ui.ctx());
    let painter = ui.painter_at(rect);
    if let Some(range) = state.selected_range {
        let x0 = rect.min.x + x_at_ns(extent, width, range.start_ns);
        let x1 = rect.min.x + x_at_ns(extent, width, range.end_ns);
        if x1 > x0 {
            painter.rect_filled(
                egui::Rect::from_min_max(egui::pos2(x0, rect.min.y), egui::pos2(x1, rect.max.y)),
                0.0,
                tokens.accents.select.gamma_multiply(0.25),
            );
        }
    }
    let max_span = strip
        .frames
        .iter()
        .map(|frame| frame.span_ns)
        .max()
        .unwrap_or(1)
        .max(1);
    for frame in &strip.frames {
        let x0 = rect.min.x + x_at_ns(extent, width, frame.start_ns);
        let x1 = rect.min.x + x_at_ns(extent, width, frame.start_ns.saturating_add(frame.span_ns));
        let height = FRAME_STRIP_HEIGHT * (frame.span_ns as f32 / max_span as f32).clamp(0.15, 1.0);
        let bar = egui::Rect::from_min_max(
            egui::pos2(x0, rect.max.y - height),
            egui::pos2(x1.max(x0 + 1.0), rect.max.y),
        );
        painter.rect_filled(bar, 1.0, tokens.data_kinds[0]);
        painter.text(
            egui::pos2(x0 + 2.0, rect.min.y + 1.0),
            egui::Align2::LEFT_TOP,
            frame.number.to_string(),
            egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
            tokens.muted,
        );
    }
    if let Some(series) = state.plotted_series(strip) {
        let max_ms = series
            .iter()
            .map(|(_, ms)| *ms)
            .fold(0.0_f64, f64::max)
            .max(0.001);
        let points: Vec<egui::Pos2> = series
            .iter()
            .filter_map(|(number, ms)| {
                let frame = strip.frames.iter().find(|frame| frame.number == *number)?;
                let x = rect.min.x + x_at_ns(extent, width, frame.start_ns.saturating_add(frame.span_ns / 2));
                let y = rect.max.y - (*ms / max_ms) as f32 * (FRAME_STRIP_HEIGHT - 4.0);
                Some(egui::pos2(x, y))
            })
            .collect();
        if points.len() >= 2 {
            painter.line(points, egui::Stroke::new(1.5, tokens.accents.ok));
        }
    }
    for marker in &state.markers {
        let x = rect.min.x + x_at_ns(extent, width, marker.time_ns);
        let color = match marker.kind {
            StripMarkerKind::Bookmark => tokens.accents.select,
            StripMarkerKind::Screenshot => tokens.accents.active,
        };
        painter.rect_filled(
            egui::Rect::from_center_size(egui::pos2(x, rect.min.y + 4.0), egui::vec2(2.0, 8.0)),
            0.0,
            color,
        );
    }
    if let Some(pos) = response.hover_pos()
        && let Some(index) = frame_index_at(strip, width, pos.x - rect.min.x)
        && let Some(frame) = strip.frames.get(index)
    {
        let ms = frame.span_ns as f64 / 1.0e6;
        let _ = response.clone().on_hover_text(tr!(
            "ed-profiler-timeline-ui-frame-hover",
            "Frame { $frame }, { $ms } ms",
            frame = frame.number,
            ms = format!("{ms:.3}")
        ));
    }
    let mut changed = false;
    let local_x = response
        .interact_pointer_pos()
        .map(|pos| pos.x - rect.min.x)
        .unwrap_or(0.0);
    let pointer_ns = ns_at_x(extent, width, local_x);
    let drag_id = ui.make_persistent_id("profiler_strip_drag");
    if response.drag_started() {
        let threshold = (extent / 80).max(1);
        let fixed = state.selected_range.map_or(pointer_ns, |range| {
            let near_start = pointer_ns.abs_diff(range.start_ns) <= threshold;
            let near_end = pointer_ns.abs_diff(range.end_ns) <= threshold;
            if near_start && !near_end {
                range.end_ns
            } else if near_end && !near_start {
                range.start_ns
            } else {
                pointer_ns
            }
        });
        ui.ctx().data_mut(|data| data.insert_temp(drag_id, fixed));
    }
    if response.double_clicked() {
        state.clear_range();
        changed = true;
    } else if response.dragged() {
        let fixed = ui
            .ctx()
            .data(|data| data.get_temp::<u64>(drag_id))
            .unwrap_or(pointer_ns);
        state.set_time_selection(strip, fixed, pointer_ns);
        changed = true;
    } else if response.clicked()
        && let Some(index) = frame_index_at(strip, width, local_x)
        && let Some(frame) = strip.frames.get(index)
    {
        let anchor_id = ui.make_persistent_id("profiler_frame_anchor");
        let number = frame.number;
        let shift = ui.input(|input| input.modifiers.shift);
        let (first, last) = if shift {
            let anchor = ui
                .ctx()
                .data(|data| data.get_temp::<u64>(anchor_id))
                .unwrap_or(number);
            (anchor, number)
        } else {
            ui.ctx().data_mut(|data| data.insert_temp(anchor_id, number));
            (number, number)
        };
        state.set_frame_selection(strip, first, last);
        changed = true;
    }
    if changed
        && state.follow_selection
        && let Some(range) = state.selected_range
    {
        effect.frame_view = Some(frame_range_in_view(extent, range, width));
    }
    changed
}

/// The frame whose bar is at `x`: a bar is as wide as its frame is long.
fn frame_index_at(strip: &TimelineStrip, width: f32, x: f32) -> Option<usize> {
    let last = strip.frames.len().checked_sub(1)?;
    if width <= 0.0 {
        return None;
    }
    let ns = ns_at_x(strip_extent_ns(strip), width, x);
    let index = strip
        .frames
        .partition_point(|frame| frame.start_ns.saturating_add(frame.span_ns) <= ns);
    Some(index.min(last))
}

fn show_table(ui: &mut egui::Ui, state: &mut ProfilerRangeState) {
    let _span = tracing::info_span!("profiler_timeline_range_table").entered();
    // Share the worker's row allocation. Virtualization then builds widgets only for visible rows.
    let Some(rows) = state.worker.latest_arc() else {
        ui.label(tr!("ed-profiler-timeline-ui-empty", "No spans in the range"));
        return;
    };
    if rows.rows.is_empty() {
        ui.label(tr!("ed-profiler-timeline-ui-empty", "No spans in the range"));
        return;
    }
    let text_height = 18.0;
    TableBuilder::new(ui)
        .id_salt("profiler_range_table")
        .striped(true)
        .resizable(false)
        .vscroll(true)
        .min_scrolled_height(36.0)
        .max_scroll_height(RANGE_TABLE_HEIGHT)
        .column(Column::remainder())
        .columns(Column::exact(72.0), 7)
        .header(text_height, |mut header| {
            header.col(|ui| {
                sort_header(
                    ui,
                    state,
                    RangeSortColumn::Name,
                    &agent_parity::PROFILER_SORT_NAME,
                    &tr!("ed-profiler-timeline-ui-col-name", "Name"),
                );
            });
            header.col(|ui| {
                sort_header(
                    ui,
                    state,
                    RangeSortColumn::Count,
                    &agent_parity::PROFILER_SORT_COUNT,
                    &tr!("ed-profiler-timeline-ui-col-count", "Count"),
                );
            });
            header.col(|ui| {
                sort_header(
                    ui,
                    state,
                    RangeSortColumn::InclusiveTotal,
                    &agent_parity::PROFILER_SORT_INCLUSIVE,
                    &tr!("ed-profiler-timeline-ui-col-inclusive", "Inclusive"),
                );
            });
            header.col(|ui| {
                sort_header(
                    ui,
                    state,
                    RangeSortColumn::ExclusiveTotal,
                    &agent_parity::PROFILER_SORT_EXCLUSIVE,
                    &tr!("ed-profiler-timeline-ui-col-exclusive", "Exclusive"),
                );
            });
            header.col(|ui| {
                sort_header(
                    ui,
                    state,
                    RangeSortColumn::Min,
                    &agent_parity::PROFILER_SORT_MIN,
                    &tr!("ed-profiler-timeline-ui-col-min", "Min"),
                );
            });
            header.col(|ui| {
                sort_header(
                    ui,
                    state,
                    RangeSortColumn::Max,
                    &agent_parity::PROFILER_SORT_MAX,
                    &tr!("ed-profiler-timeline-ui-col-max", "Max"),
                );
            });
            header.col(|ui| {
                sort_header(
                    ui,
                    state,
                    RangeSortColumn::Mean,
                    &agent_parity::PROFILER_SORT_MEAN,
                    &tr!("ed-profiler-timeline-ui-col-mean", "Mean"),
                );
            });
            header.col(|ui| {
                sort_header(
                    ui,
                    state,
                    RangeSortColumn::Median,
                    &agent_parity::PROFILER_SORT_MEDIAN,
                    &tr!("ed-profiler-timeline-ui-col-median", "Median"),
                );
            });
        })
        .body(|body| {
            let count = rows.rows.len();
            body.rows(text_height, count, |mut row| {
                let index = row.index();
                row.col(|ui| {
                    let item = &rows.rows[index];
                    let spoken = row_label(item);
                    let response = ui.add(egui::Label::new(spoken).sense(egui::Sense::click()));
                    if response.clicked() {
                        state.highlighted_span = Some(item.name.clone());
                    }
                });
                row.col(|ui| {
                    ui.label(rows.rows[index].count.to_string());
                });
                row.col(|ui| {
                    ui.label(format_ms(rows.rows[index].inclusive_total_ms));
                });
                row.col(|ui| {
                    ui.label(format_ms(rows.rows[index].exclusive_total_ms));
                });
                row.col(|ui| {
                    ui.label(format_ms(rows.rows[index].min_ms));
                });
                row.col(|ui| {
                    ui.label(format_ms(rows.rows[index].max_ms));
                });
                row.col(|ui| {
                    ui.label(format_ms(rows.rows[index].mean_ms));
                });
                row.col(|ui| {
                    ui.label(format_ms(rows.rows[index].median_ms));
                });
            });
        });
}

fn row_label(row: &RangeTableRow) -> String {
    if let Some(group) = &row.group {
        tr!(
            "ed-profiler-timeline-ui-grouped-row",
            "{ $group }, { $name }, count { $count }",
            group = group,
            name = row.name,
            count = row.count
        )
    } else {
        tr!(
            "ed-profiler-timeline-ui-row",
            "{ $name }, count { $count }",
            name = row.name,
            count = row.count
        )
    }
}

fn format_ms(value: f64) -> String {
    format!("{value:.3}")
}

fn sort_header(
    ui: &mut egui::Ui,
    state: &mut ProfilerRangeState,
    column: RangeSortColumn,
    action: &EditorAction,
    text: &str,
) {
    if action_button_text(ui, action, text).clicked() {
        if state.table_options.sort == column {
            state.table_options.descending = !state.table_options.descending;
        } else {
            state.table_options.sort = column;
            state.table_options.descending = column != RangeSortColumn::Name;
        }
    }
}

fn show_row_actions(
    ui: &mut egui::Ui,
    state: &mut ProfilerRangeState,
    strip: &TimelineStrip,
    effect: &mut TimelineUiEffect,
) {
    let rows = state.worker.latest_arc();
    let highlighted = state
        .highlighted_span
        .clone()
        .or_else(|| state.selected_span.as_ref().map(|span| span.name.clone()));
    ui.horizontal_wrapped(|ui| {
        if action_enabled(
            ui,
            highlighted.is_some(),
            &agent_parity::PROFILER_JUMP_LONGEST,
            None,
        )
        .clicked()
            && let Some(span) = state.jump_highlighted(strip, JumpKind::Longest)
        {
            effect.frame_view = Some(frame_span_in_view(
                strip_extent_ns(strip),
                &span,
                ui.available_width(),
            ));
        }
        if action_enabled(
            ui,
            highlighted.is_some(),
            &agent_parity::PROFILER_JUMP_SHORTEST,
            None,
        )
        .clicked()
            && let Some(span) = state.jump_highlighted(strip, JumpKind::Shortest)
        {
            effect.frame_view = Some(frame_span_in_view(
                strip_extent_ns(strip),
                &span,
                ui.available_width(),
            ));
        }
        if action_enabled(
            ui,
            state.highlighted_span.is_some(),
            &agent_parity::PROFILER_ISOLATE,
            None,
        )
        .clicked()
            && let Some(name) = state.highlighted_span.clone()
        {
            state.toggle_isolate(&name);
        }
        if action_enabled(
            ui,
            state.highlighted_span.is_some(),
            &agent_parity::PROFILER_PLOT_SPAN,
            None,
        )
        .clicked()
            && let Some(name) = state.highlighted_span.clone()
        {
            if state.plotted_span.as_deref() == Some(name.as_str()) {
                state.plotted_span = None;
            } else {
                state.plotted_span = Some(name);
            }
        }
        if action_enabled(ui, highlighted.is_some(), &agent_parity::PROFILER_COPY_ROW, None).clicked()
            && let Some(name) = &highlighted
            && let Some(row) = rows
                .as_ref()
                .and_then(|table| table.rows.iter().find(|row| &row.name == name))
        {
            ui.ctx().copy_text(format_rows_tsv(std::slice::from_ref(row)));
        }
    });
}

fn show_marker_buttons(ui: &mut egui::Ui, state: &mut ProfilerRangeState, strip: &TimelineStrip) -> bool {
    if state.markers.is_empty() {
        return false;
    }
    let _span = tracing::info_span!("profiler_strip_markers").entered();
    let mut jump: Option<(u64, u64)> = None;
    ui.horizontal_wrapped(|ui| {
        for marker in &state.markers {
            let spoken = match marker.kind {
                StripMarkerKind::Bookmark => tr!(
                    "ed-profiler-timeline-ui-bookmark",
                    "Bookmark { $label }",
                    label = marker.label.as_str()
                ),
                StripMarkerKind::Screenshot => tr!(
                    "ed-profiler-timeline-ui-screenshot",
                    "Screenshot { $label }",
                    label = marker.label.as_str()
                ),
            };
            if ui.button(spoken).clicked() {
                let end = marker.time_ns.saturating_add(1);
                jump = Some((marker.time_ns, end));
            }
        }
    });
    let Some((start, end)) = jump else {
        return false;
    };
    state.set_time_selection(strip, start, end);
    true
}

fn call_tree_stamp(state: &ProfilerRangeState, strip: &TimelineStrip) -> u64 {
    let mut hasher = DefaultHasher::new();
    state.highlighted_span.hash(&mut hasher);
    state.call_tree_depth.hash(&mut hasher);
    state.table_options.clip_to_range.hash(&mut hasher);
    state.table_options.threads.hash(&mut hasher);
    if let Some(range) = state.selected_range {
        range.start_ns.hash(&mut hasher);
        range.end_ns.hash(&mut hasher);
    }
    strip.frames.len().hash(&mut hasher);
    strip_extent_ns(strip).hash(&mut hasher);
    for thread in &strip.combined.threads {
        thread.name.hash(&mut hasher);
        thread.spans.len().hash(&mut hasher);
    }
    // Zero means the cache is stale (an agent write clears it).
    hasher.finish() | 1
}

fn ensure_call_trees(state: &mut ProfilerRangeState, strip: &TimelineStrip) {
    let Some(span) = state.highlighted_span.clone() else {
        state.call_trees = None;
        state.call_tree_stamp = 0;
        return;
    };
    let stamp = call_tree_stamp(state, strip);
    if state.call_tree_stamp == stamp && state.call_trees.is_some() {
        return;
    }
    let threads = state.table_options.threads.clone();
    let trees = compute_call_trees(
        strip,
        state.selected_range,
        &span,
        state.call_tree_depth,
        threads.as_deref(),
        state.table_options.clip_to_range,
    );
    state.call_trees = Some(trees);
    state.call_tree_stamp = stamp;
}

fn show_call_trees(ui: &mut egui::Ui, state: &mut ProfilerRangeState, strip: &TimelineStrip) {
    if state.highlighted_span.is_none() {
        return;
    }
    let _span = tracing::info_span!("profiler_call_tree_ui").entered();
    ensure_call_trees(state, strip);
    ui.horizontal(|ui| {
        let _ = action_button(ui, &agent_parity::PROFILER_CALLERS);
        let _ = action_button(ui, &agent_parity::PROFILER_CALLEES);
    });
    let Some(trees) = state.call_trees.as_ref() else {
        return;
    };
    show_tree_table(
        ui,
        "profiler_callers",
        &tr!("ed-profiler-timeline-ui-caller-path", "Caller path"),
        "caller",
        &trees.callers,
    );
    show_tree_table(
        ui,
        "profiler_callees",
        &tr!("ed-profiler-timeline-ui-callee-path", "Callee path"),
        "callee",
        &trees.callees,
    );
}

fn show_tree_table(ui: &mut egui::Ui, salt: &str, header: &str, kind: &str, root: &CallTreeNode) {
    let mut rows = Vec::new();
    flatten_tree(kind, root, 0, &mut rows);
    let text_height = 18.0;
    TableBuilder::new(ui)
        .id_salt(salt)
        .striped(true)
        .resizable(false)
        .vscroll(true)
        .min_scrolled_height(18.0)
        .max_scroll_height(RANGE_TABLE_HEIGHT)
        .column(Column::remainder())
        .header(text_height, |mut head| {
            head.col(|ui| {
                ui.label(header);
            });
        })
        .body(|body| {
            body.rows(text_height, rows.len(), |mut row| {
                let index = row.index();
                let spoken = rows[index].clone();
                row.col(|ui| {
                    ui.label(spoken);
                });
            });
        });
}

fn flatten_tree(kind: &str, node: &CallTreeNode, depth: usize, out: &mut Vec<String>) {
    out.push(tree_row_label(kind, depth, node));
    for child in &node.children {
        flatten_tree(kind, child, depth.saturating_add(1), out);
    }
}

fn tree_row_label(kind: &str, depth: usize, node: &CallTreeNode) -> String {
    let pad = "  ".repeat(depth.min(32));
    let ms = format!("{:.3}", node.inclusive_ms);
    if kind == "caller" {
        tr!(
            "ed-profiler-timeline-ui-caller-row",
            "{ $pad }Caller { $name }, count { $count }, inclusive { $ms } ms",
            pad = pad.as_str(),
            name = node.name.as_str(),
            count = node.count,
            ms = ms.as_str()
        )
    } else {
        tr!(
            "ed-profiler-timeline-ui-callee-row",
            "{ $pad }Callee { $name }, count { $count }, inclusive { $ms } ms",
            pad = pad.as_str(),
            name = node.name.as_str(),
            count = node.count,
            ms = ms.as_str()
        )
    }
}

fn show_status(ui: &mut egui::Ui, state: &ProfilerRangeState) {
    if let Some(span) = &state.selected_span {
        ui.label(tr!(
            "ed-profiler-timeline-ui-selected",
            "Selected { $name }, { $ms } ms",
            name = span.name,
            ms = format!("{:.3}", span.duration_ms)
        ));
    } else {
        ui.label(tr!("ed-profiler-timeline-ui-none", "No span selected"));
    }
    if state.worker.is_busy() {
        ui.label(tr!("ed-profiler-timeline-ui-busy", "Updating the range table"));
    }
    if state.range_clipped {
        ui.label(tr!(
            "ed-profiler-timeline-ui-clipped",
            "The range was clipped to retained history"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::{BarPaint, bar_fill, ns_at_x, x_at_ns};
    use crate::profiler_range::{SpanColorMode, SpanVisualState, span_name_palette_index};
    use crate::theme::ThemeTokens;

    #[test]
    fn ns_mapping_is_linear_across_the_strip() {
        assert_eq!(ns_at_x(3_000_000, 300.0, 0.0), 0);
        assert_eq!(ns_at_x(3_000_000, 300.0, 300.0), 3_000_000);
        assert_eq!(ns_at_x(3_000_000, 300.0, 150.0), 1_500_000);
        assert!((x_at_ns(3_000_000, 300.0, 1_500_000) - 150.0).abs() < 0.01);
        assert_eq!(ns_at_x(0, 100.0, 40.0), 0);
    }

    #[test]
    fn bar_fill_uses_theme_tokens_and_visual_state() {
        let tokens = ThemeTokens::regia_default();
        let paint = |visual, duration_ms, count| BarPaint {
            mode: SpanColorMode::ByName,
            visual,
            duration_ms,
            count,
            min_ms: 0.1,
            max_ms: 3.0,
        };
        let merged = bar_fill(&tokens, "sim", paint(SpanVisualState::Normal, 1.0, 2));
        assert_eq!(merged, tokens.data_kinds[7]);
        let named = bar_fill(&tokens, "sim", paint(SpanVisualState::Normal, 1.0, 1));
        let index = span_name_palette_index("sim", tokens.data_kinds.len());
        assert_eq!(named, tokens.data_kinds[index]);
        let again = bar_fill(&tokens, "sim", paint(SpanVisualState::Normal, 2.0, 1));
        assert_eq!(again, named);
        let selected = bar_fill(&tokens, "sim", paint(SpanVisualState::Selected, 1.0, 1));
        assert_ne!(selected, named);
        let dimmed = bar_fill(&tokens, "sim", paint(SpanVisualState::Dimmed, 1.0, 1));
        assert_eq!(dimmed, named.gamma_multiply(0.35));
    }

    #[test]
    fn retained_strip_and_table_are_shared_across_repaints() {
        use std::sync::Arc;

        use regia::telemetry::profile_capture::{
            CaptureSpan, CaptureStripFrame, CaptureThread, CaptureTimelineFrame,
        };
        use regia::telemetry::range_analysis::RangeTableOptions;

        let spans: Vec<_> = (0..4_000)
            .map(|i| CaptureSpan {
                name: if i % 2 == 0 {
                    "sim".to_owned()
                } else {
                    "render".to_owned()
                },
                start_ns: i * 10,
                end_ns: i * 10 + 5,
                depth: 0,
            })
            .collect();
        let frame = Arc::new(CaptureTimelineFrame {
            number: 7,
            frame_ns: 40_000,
            dropped: 0,
            threads: vec![CaptureThread {
                index: 0,
                name: "main".to_owned(),
                spans,
            }],
        });
        let frames = vec![CaptureStripFrame {
            number: 7,
            frame_ns: 40_000,
            start_ns: 0,
            span_ns: 40_000,
            dropped: 0,
        }];
        let mut state = crate::profiler_range::ProfilerRangeState::default();
        let first = state.retained_strip("edit", &frame, &frames);
        let second = state.retained_strip("edit", &frame, &frames);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(first.combined.span_count(), 4_000);
        assert!(
            state
                .retained_strip_if_same(first.as_ref())
                .is_some_and(|shared| Arc::ptr_eq(&shared, &first))
        );

        state.plotted_span = Some("sim".to_owned());
        let series_a = state.plotted_series(first.as_ref()).expect("series");
        let series_b = state.plotted_series(first.as_ref()).expect("series");
        assert!(Arc::ptr_eq(&series_a, &series_b));
        assert_eq!(series_a.len(), 1);

        let hash = crate::profiler_range::range_request_hash(
            "edit",
            first.as_ref(),
            None,
            false,
            &RangeTableOptions::default(),
        );
        state.worker.request(
            hash,
            Arc::clone(&first),
            None,
            false,
            RangeTableOptions::default(),
        );
        let rows_a = state.worker.latest_arc().expect("table");
        let rows_b = state.worker.latest_arc().expect("table");
        assert!(Arc::ptr_eq(&rows_a, &rows_b));
        assert!(rows_a.rows.len() < first.combined.span_count());
        assert!(state.worker.has_hash(hash));
    }

    /// A strip of frames `first`, `first + 1`, ... each `ms` long and holding `sims` spans `sim`.
    fn strip_of(first: u64, ms: &[u64], sims: u64) -> regia::telemetry::profile_capture::TimelineStrip {
        use regia::telemetry::profile_capture::{
            CaptureSpan, CaptureThread, CaptureTimelineFrame, timeline_strip,
        };
        let frames: Vec<_> = ms
            .iter()
            .zip(first..)
            .map(|(ms, number)| CaptureTimelineFrame {
                number,
                frame_ns: ms * 1_000_000,
                dropped: 0,
                threads: vec![CaptureThread {
                    index: 0,
                    name: "main".to_owned(),
                    spans: (0..sims)
                        .map(|i| CaptureSpan {
                            name: "sim".to_owned(),
                            start_ns: i * 1_000,
                            end_ns: i * 1_000 + 500,
                            depth: 0,
                        })
                        .collect(),
                }],
            })
            .collect();
        timeline_strip(&frames)
    }

    fn tools_frame(
        ctx: &egui::Context,
        state: &mut crate::profiler_range::ProfilerRangeState,
        strip: &regia::telemetry::profile_capture::TimelineStrip,
        events: Vec<egui::Event>,
    ) -> egui::accesskit::TreeUpdate {
        crate::canvas_keys::test_input::frame(ctx, [1000.0, 900.0], events, |ui| {
            let _ = super::show_range_tools(ui, state, strip, "edit");
        })
    }

    /// The matches belong to the strip on screen: new frames, or the same frames with other spans
    /// or times, are searched again without an edit of the query.
    #[test]
    fn a_changed_strip_is_searched_again() {
        let ctx = egui::Context::default();
        let mut state = crate::profiler_range::ProfilerRangeState::default();
        state.search.query = "sim".into();
        tools_frame(&ctx, &mut state, &strip_of(7, &[3], 1), vec![]);
        assert_eq!(state.search_matches.len(), 1);
        tools_frame(&ctx, &mut state, &strip_of(7, &[3], 3), vec![]);
        assert_eq!(state.search_matches.len(), 3);
        tools_frame(&ctx, &mut state, &strip_of(8, &[3], 3), vec![]);
        assert_eq!(state.search_matches[0].frame, Some(8));
        tools_frame(&ctx, &mut state, &strip_of(8, &[3, 5], 3), vec![]);
        assert_eq!(state.search_matches.len(), 6);
    }

    /// A click selects the frame whose bar is under the pointer: bars are as wide as their frame
    /// is long.
    #[test]
    fn a_click_on_the_frame_strip_selects_the_bar_under_the_pointer() {
        let ctx = egui::Context::default();
        let mut state = crate::profiler_range::ProfilerRangeState::default();
        let strip = strip_of(10, &[1, 98, 1], 1);
        tools_frame(&ctx, &mut state, &strip, vec![]);
        let tree = tools_frame(&ctx, &mut state, &strip, vec![]);
        let rect = tree
            .nodes
            .iter()
            .filter(|(_, n)| n.label() == Some("Frame strip, 3 frames"))
            .find_map(|(_, n)| n.bounds())
            .expect("the strip has bounds");
        for (part, start_ns) in [
            (0.25, 1_000_000),
            (0.9, 1_000_000),
            (0.999, 99_000_000),
            (0.002, 0),
        ] {
            let pos = egui::pos2(
                (rect.x0 + (rect.x1 - rect.x0) * part) as f32,
                ((rect.y0 + rect.y1) / 2.0) as f32,
            );
            let button = |pressed| egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            tools_frame(&ctx, &mut state, &strip, vec![egui::Event::PointerMoved(pos)]);
            tools_frame(&ctx, &mut state, &strip, vec![button(true)]);
            tools_frame(&ctx, &mut state, &strip, vec![button(false)]);
            assert_eq!(
                state.selected_range.map(|r| r.start_ns),
                Some(start_ns),
                "at {part} of the strip"
            );
        }
    }
}
