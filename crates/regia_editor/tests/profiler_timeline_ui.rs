// SPDX-License-Identifier: MPL-2.0
//! PRF-02: the Profiler Timeline range table, frame strip and span search, driven through
//! AccessKit the way a keyboard user reaches them (`egui_kittest`).

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use regia::telemetry::profile_capture::{CaptureSpan, CaptureThread, CaptureTimelineFrame, timeline_strip};
use regia::telemetry::range_analysis::{RangeAggregationMode, compute_range_table};
use regia_editor::a11y_audit;
use regia_editor::profiler_range::{ProfilerRangeState, StripMarker, StripMarkerKind};
use regia_editor::profiler_timeline_ui::show_range_tools;

struct TimelineUi {
    range: ProfilerRangeState,
    strip: regia::telemetry::profile_capture::TimelineStrip,
}

fn sample_strip() -> regia::telemetry::profile_capture::TimelineStrip {
    let frame = |number: u64, spans: Vec<CaptureSpan>| CaptureTimelineFrame {
        number,
        frame_ns: 3_000_000,
        dropped: 0,
        threads: vec![CaptureThread {
            index: 0,
            name: "main".to_owned(),
            spans,
        }],
    };
    let sim = |start_ns, end_ns| CaptureSpan {
        name: "sim".to_owned(),
        start_ns,
        end_ns,
        depth: 0,
    };
    let render = CaptureSpan {
        name: "render".to_owned(),
        start_ns: 2_000_000,
        end_ns: 3_000_000,
        depth: 0,
    };
    timeline_strip(&[
        frame(10, vec![sim(1_000_000, 2_000_000), render]),
        frame(11, vec![sim(0, 3_000_000)]),
        frame(12, vec![sim(0, 1_000_000), sim(1_000_000, 2_000_000)]),
    ])
}

fn harness(scale: f32) -> Harness<'static, TimelineUi> {
    let strip = sample_strip();
    Harness::builder()
        .with_size(egui::vec2(1400.0, 900.0))
        .with_pixels_per_point(scale)
        .build_ui_state(
            |ui, state: &mut TimelineUi| {
                let _ = show_range_tools(ui, &mut state.range, &state.strip, "edit");
            },
            TimelineUi {
                range: ProfilerRangeState::default(),
                strip,
            },
        )
}

fn unnamed_at(scale: f32) -> Vec<String> {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    ctx.set_pixels_per_point(scale);
    let mut state = TimelineUi {
        range: ProfilerRangeState::default(),
        strip: sample_strip(),
    };
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1400.0, 900.0),
        )),
        focused: true,
        ..Default::default()
    };
    let mut output = ctx.run_ui(raw, |ui| {
        let _ = show_range_tools(ui, &mut state.range, &state.strip, "edit");
    });
    output.textures_delta.clear();
    let update = output
        .platform_output
        .accesskit_update
        .expect("AccessKit is enabled");
    a11y_audit::unnamed_widgets(&update)
}

fn rows_match(state: &TimelineUi) {
    let table = state
        .range
        .worker
        .latest()
        .expect("the range table is ready for a three-frame strip");
    let expected = compute_range_table(
        &state.strip,
        state.range.selected_range,
        state.range.range_clipped,
        &state.range.table_options,
    );
    assert_eq!(table.rows, expected.rows);
}

fn prf_02_profiler_timeline_range_table_search_ui(scale: f32) {
    let mut harness = harness(scale);
    harness.run();
    rows_match(harness.state());

    harness.get_by_label("Per frame").click();
    harness.run();
    assert_eq!(
        harness.state().range.table_options.mode,
        RangeAggregationMode::PerFrame
    );
    rows_match(harness.state());

    harness.get_by_label("Inclusive").click();
    harness.run();
    assert!(!harness.state().range.table_options.descending);
    rows_match(harness.state());

    harness.get_by_label("sim, count 4").click();
    harness.run();
    assert_eq!(harness.state().range.highlighted_span.as_deref(), Some("sim"));
    harness.get_by_label("Jump to longest").click();
    harness.run();
    let jumped = harness
        .state()
        .range
        .selected_span
        .clone()
        .expect("jump selects the longest sim");
    assert_eq!(jumped.name, "sim");
    assert!(
        (jumped.duration_ms - 3.0).abs() < 1.0e-6,
        "{}",
        jumped.duration_ms
    );

    harness.get_by_label("Find spans").focus();
    harness.run();
    harness.get_by_label("Find spans").type_text("sim");
    harness.run();
    assert_eq!(harness.state().range.search_matches.len(), 4);
    assert!(harness.query_by_label("0 of 4").is_some());

    harness.state_mut().range.search_index = None;
    harness.state_mut().range.selected_span = None;
    harness.get_by_label("Previous match").click();
    harness.run();
    let last = harness.state().range.search_matches.len() - 1;
    assert_eq!(harness.state().range.search_index, Some(last));

    harness.state_mut().range.search_index = None;
    harness.state_mut().range.selected_span = None;
    harness.get_by_label("Next match").click();
    harness.run();
    assert_eq!(harness.state().range.search_index, Some(0));
    assert!(harness.query_by_label("1 of 4").is_some());

    harness.state_mut().range.search_index = Some(last);
    harness.state_mut().range.search_wrap = false;
    let cursor = harness.state().range.search_matches[last].clone();
    harness.state_mut().range.selected_span = Some(cursor);
    harness.get_by_label("Next match").click();
    harness.run();
    assert_eq!(harness.state().range.search_index, Some(last));

    harness.get_by_label("Wrap search").click();
    harness.run();
    assert!(harness.state().range.search_wrap);
    harness.get_by_label("Next match").click();
    harness.run();
    assert_eq!(harness.state().range.search_index, Some(0));

    harness.get_by_label("Frame strip, 3 frames").click();
    harness.run();
    assert!(harness.state().range.selected_range.is_some());
    rows_match(harness.state());

    assert!(harness.query_by_label("Export CSV").is_some());
    assert!(harness.query_by_label("Export span CSV").is_some());
    harness.get_by_label("Export CSV").click();
    harness.run();
    assert!(harness.state().range.export_table);

    let unnamed = unnamed_at(scale);
    assert!(
        unnamed.is_empty(),
        "scale {scale}: unnamed interactive widgets: {unnamed:?}"
    );
}

#[test]
fn prf_09_span_row_shows_caller_and_callee_view() {
    let mut harness = harness(1.0);
    harness.run();
    assert!(harness.query_by_label("Callers").is_none());
    harness.get_by_label("sim, count 4").click();
    harness.run();
    harness.get_by_label("Callers");
    harness.get_by_label("Callees");
    let trees = harness
        .state()
        .range
        .call_trees
        .clone()
        .expect("editor.profiler_call_trees");
    assert_eq!(trees.span, "sim");
    assert!(trees.callers.count >= 1, "{}", trees.callers.count);
    harness.state_mut().range.markers.push(StripMarker {
        kind: StripMarkerKind::Bookmark,
        time_ns: 1_000,
        label: "spike".to_owned(),
        path: None,
    });
    harness.run();
    harness.get_by_label("Bookmark spike");
}

#[test]
fn prf_02_profiler_timeline_range_table_search_ui_at_100_percent() {
    prf_02_profiler_timeline_range_table_search_ui(1.0);
}

#[test]
fn prf_02_profiler_timeline_range_table_search_ui_at_200_percent() {
    prf_02_profiler_timeline_range_table_search_ui(2.0);
}
