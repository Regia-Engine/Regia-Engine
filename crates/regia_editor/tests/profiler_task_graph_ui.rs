// SPDX-License-Identifier: MPL-2.0
//! PRF-21: the Profiler Timeline draws one frame's task links, the critical path and a
//! context switch. The harness reaches the controls through AccessKit (`egui_kittest`).

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use regia::telemetry::profile_capture::{CaptureSpan, CaptureThread, CaptureTimelineFrame};
use regia_editor::a11y_audit;
use regia_editor::profiler_task_graph_ui::{
    TaskGraphUiState, TaskLinkFilter, VISIBLE_LINK_ROWS, link_is_shown, link_label, show_task_links,
    step_link_selection, visible_row_range,
};
use regia_editor::task_graph::{CoreRun, TaskGraphInput, TaskLinkKind, build_task_graph};

struct GraphUi {
    state: TaskGraphUiState,
    frame: CaptureTimelineFrame,
}

fn span(name: &str, start_ns: u64, end_ns: u64, depth: u16) -> CaptureSpan {
    CaptureSpan {
        name: name.to_owned(),
        start_ns,
        end_ns,
        depth,
    }
}

/// Parent wraps two children. The child chain is longer than the parent's exclusive time,
/// so the follows link is on the critical path and the contains links are not.
fn nested_frame() -> CaptureTimelineFrame {
    CaptureTimelineFrame {
        number: 7,
        frame_ns: 100,
        dropped: 0,
        threads: vec![CaptureThread {
            index: 0,
            name: "main".to_owned(),
            spans: vec![
                span("parent", 0, 100, 0),
                span("early", 0, 10, 1),
                span("late", 50, 100, 1),
            ],
        }],
    }
}

fn sample_runs() -> Vec<CoreRun> {
    vec![
        CoreRun {
            core: 0,
            thread: 0,
            start_ns: 0,
            end_ns: 40,
        },
        CoreRun {
            core: 0,
            thread: 1,
            start_ns: 40,
            end_ns: 80,
        },
    ]
}

fn long_frame() -> CaptureTimelineFrame {
    let spans = (0..40)
        .map(|i| span(&format!("s{i}"), i * 10, i * 10 + 5, 0))
        .collect();
    CaptureTimelineFrame {
        number: 11,
        frame_ns: 400,
        dropped: 0,
        threads: vec![CaptureThread {
            index: 0,
            name: "main".to_owned(),
            spans,
        }],
    }
}

fn harness(scale: f32, frame: CaptureTimelineFrame, runs: Vec<CoreRun>) -> Harness<'static, GraphUi> {
    let mut state = TaskGraphUiState::default();
    state.core_runs = runs;
    Harness::builder()
        .with_size(egui::vec2(1100.0, 900.0))
        .with_pixels_per_point(scale)
        .build_ui_state(
            |ui, ui_state: &mut GraphUi| {
                show_task_links(ui, &mut ui_state.state, &ui_state.frame);
            },
            GraphUi { state, frame },
        )
}

fn unnamed(scale: f32, frame: &CaptureTimelineFrame, runs: &[CoreRun]) -> Vec<String> {
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    ctx.set_pixels_per_point(scale);
    let mut state = TaskGraphUiState::default();
    state.core_runs = runs.to_vec();
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1100.0, 900.0),
        )),
        focused: true,
        ..Default::default()
    };
    let frame = frame.clone();
    let mut output = ctx.run_ui(raw, |ui| {
        show_task_links(ui, &mut state, &frame);
    });
    output.textures_delta.clear();
    match output.platform_output.accesskit_update {
        Some(update) => a11y_audit::unnamed_widgets(&update),
        None => panic!("AccessKit is enabled"),
    }
}

fn the_profiler_shows_task_links_for_a_frame(scale: f32) {
    let frame = nested_frame();
    let runs = sample_runs();
    let mut harness = harness(scale, frame.clone(), runs.clone());
    harness.run();

    harness.get_by_label("follows early to late, critical path");
    harness.get_by_label("contains parent to early");
    harness.get_by_label("contains parent to late");
    harness.get_by_label("context switch on core 0, thread 0 to thread 1");
    harness.get_by_label("core 0");
    harness.get_by_label("Task links, frame 7, 3 links");
    harness.get_by_label("Task link graph, 3 links");
    assert!(
        harness
            .query_by_label("No core schedule for this frame")
            .is_none()
    );
    assert!(
        harness
            .query_by_label("A wait cycle has no critical path")
            .is_none()
    );
    let unnamed = unnamed(scale, &frame, &runs);
    assert!(
        unnamed.is_empty(),
        "scale {scale}: unnamed interactive widgets: {unnamed:?}"
    );

    harness.get_by_label("Critical path only").click();
    harness.run();
    assert!(harness.query_by_label("contains parent to early").is_none());
    assert!(harness.query_by_label("contains parent to late").is_none());
    assert!(
        harness
            .query_by_label("follows early to late, critical path")
            .is_some()
    );
    assert!(harness.state().state.filter.critical_only());
    harness.get_by_label("Critical path only").click();
    harness.run();
    assert!(harness.query_by_label("contains parent to early").is_some());
    assert!(!harness.state().state.filter.critical_only());

    harness.get_by_label("Show contains").click();
    harness.run();
    assert!(harness.query_by_label("contains parent to early").is_none());
    assert!(
        harness
            .query_by_label("follows early to late, critical path")
            .is_some()
    );
    assert!(!harness.state().state.filter.shows_kind(TaskLinkKind::Contains));
    harness.get_by_label("Show contains").click();
    harness.run();
    assert!(harness.query_by_label("contains parent to early").is_some());
    assert!(harness.state().state.filter.shows_kind(TaskLinkKind::Contains));

    harness.state_mut().state.core_runs.clear();
    harness.run();
    assert!(
        harness
            .query_by_label("context switch on core 0, thread 0 to thread 1")
            .is_none()
    );
    assert!(
        harness
            .query_by_label("No core schedule for this frame")
            .is_some()
    );
    assert!(
        harness
            .query_by_label("follows early to late, critical path")
            .is_some()
    );

    harness.state_mut().state.selected_link = None;
    harness.get_by_label("contains parent to early").focus();
    harness.run();
    harness.key_press(egui::Key::ArrowDown);
    harness.run();
    assert_eq!(harness.state().state.selected_link, Some(1));

    harness.get_by_label("Show contains").focus();
    harness.run();
    harness.key_press(egui::Key::Space);
    harness.run();
    assert!(!harness.state().state.filter.shows_kind(TaskLinkKind::Contains));
    harness.key_press(egui::Key::Tab);
    harness.run();
    harness.key_press(egui::Key::Space);
    harness.run();
    assert!(!harness.state().state.filter.shows_kind(TaskLinkKind::Follows));
}

fn a_long_link_list_draws_only_the_visible_rows(scale: f32) {
    let frame = long_frame();
    let mut harness = harness(scale, frame.clone(), Vec::new());
    harness.run();
    harness.get_by_label("Task links, frame 11, 39 links");
    harness.get_by_label("follows s0 to s1, critical path");
    assert!(
        harness
            .query_by_label("follows s38 to s39, critical path")
            .is_none()
    );
    let shown = harness.query_all_by_label_contains("follows s").count();
    assert!(shown > 0, "scale {scale}: visible follows rows: {shown}");
    assert!(shown < 39, "scale {scale}: visible follows rows: {shown}");
    let unnamed = unnamed(scale, &frame, &[]);
    assert!(
        unnamed.is_empty(),
        "scale {scale}: unnamed interactive widgets: {unnamed:?}"
    );
}

#[test]
fn the_profiler_shows_task_links_for_a_frame_at_100_percent() {
    the_profiler_shows_task_links_for_a_frame(1.0);
}

#[test]
fn the_profiler_shows_task_links_for_a_frame_at_200_percent() {
    the_profiler_shows_task_links_for_a_frame(2.0);
}

#[test]
fn a_long_link_list_draws_only_the_visible_rows_at_100_percent() {
    a_long_link_list_draws_only_the_visible_rows(1.0);
}

#[test]
fn a_long_link_list_draws_only_the_visible_rows_at_200_percent() {
    a_long_link_list_draws_only_the_visible_rows(2.0);
}

#[test]
fn link_labels_name_the_frame_links_and_the_critical_path() {
    let frame = nested_frame();
    let graph = build_task_graph(&TaskGraphInput {
        frame: &frame,
        waits: &[],
        core_runs: &[],
        max_nodes: 64,
    });
    let labels: Vec<String> = graph.links.iter().map(|link| link_label(&graph, link)).collect();
    assert!(labels.iter().any(|label| label == "contains parent to early"));
    assert!(labels.iter().any(|label| label == "contains parent to late"));
    assert!(
        labels
            .iter()
            .any(|label| label == "follows early to late, critical path")
    );
}

#[test]
fn filters_hide_contains_and_can_keep_only_the_critical_path() {
    let frame = nested_frame();
    let graph = build_task_graph(&TaskGraphInput {
        frame: &frame,
        waits: &[],
        core_runs: &[],
        max_nodes: 64,
    });
    let follows = graph
        .links
        .iter()
        .find(|link| link.kind == TaskLinkKind::Follows)
        .copied();
    let follows = match follows {
        Some(link) => link,
        None => panic!("follows link"),
    };
    let contains = graph
        .links
        .iter()
        .find(|link| link.kind == TaskLinkKind::Contains)
        .copied();
    let contains = match contains {
        Some(link) => link,
        None => panic!("contains link"),
    };
    let mut filter = TaskLinkFilter::default();
    assert!(link_is_shown(&follows, &filter));
    assert!(link_is_shown(&contains, &filter));
    filter.set_kind(TaskLinkKind::Contains, false);
    assert!(!link_is_shown(&contains, &filter));
    assert!(link_is_shown(&follows, &filter));
    filter.set_kind(TaskLinkKind::Contains, true);
    filter.set_critical_only(true);
    assert!(link_is_shown(&follows, &filter));
    assert!(!link_is_shown(&contains, &filter));
    assert!(!contains.on_critical_path);
    assert!(follows.on_critical_path);
}

#[test]
fn arrow_keys_step_the_link_selection() {
    assert_eq!(step_link_selection(None, 0, true), None);
    assert_eq!(step_link_selection(None, 3, true), Some(0));
    assert_eq!(step_link_selection(None, 3, false), Some(2));
    assert_eq!(step_link_selection(Some(0), 3, true), Some(1));
    assert_eq!(step_link_selection(Some(0), 3, false), Some(0));
    // Down on the last row stays there.
    assert_eq!(step_link_selection(Some(2), 3, true), Some(2));
    // The index is past the end: the list shrank under the selection. That index is
    // not a row, so Up lands on the last row and Down on the first. Clamping and then
    // stepping would skip the last row on Up.
    assert_eq!(step_link_selection(Some(9), 3, false), Some(2));
    assert_eq!(step_link_selection(Some(9), 3, true), Some(0));
}

#[test]
fn up_after_the_list_shrinks_lands_on_the_last_row() {
    let frame = nested_frame();
    let mut harness = harness(1.0, frame, Vec::new());
    harness.run();
    harness.get_by_label("Task links, frame 7, 3 links");
    harness.state_mut().state.selected_link = Some(9);
    harness
        .get_by_label("follows early to late, critical path")
        .focus();
    harness.run();
    harness.key_press(egui::Key::ArrowUp);
    harness.run();
    assert_eq!(harness.state().state.selected_link, Some(2));
}

#[test]
fn a_long_link_list_keeps_a_bounded_visible_window() {
    let frame = long_frame();
    let graph = build_task_graph(&TaskGraphInput {
        frame: &frame,
        waits: &[],
        core_runs: &[],
        max_nodes: 64,
    });
    let follows = graph
        .links
        .iter()
        .filter(|link| link.kind == TaskLinkKind::Follows)
        .count();
    assert_eq!(follows, 39);
    assert!(graph.links.iter().all(|link| link.on_critical_path));
    assert_eq!(visible_row_range(0.0, 20.0, 100.0, 500), 0..6);
    assert_eq!(visible_row_range(100.0, 20.0, 100.0, 500), 5..11);
    assert_eq!(visible_row_range(0.0, 0.0, 100.0, 500), 0..0);
    assert_eq!(visible_row_range(0.0, 20.0, 0.0, 500), 0..0);
    assert_eq!(visible_row_range(0.0, 20.0, -1.0, 500), 0..0);
    let window = visible_row_range(0.0, 20.0, 20.0 * VISIBLE_LINK_ROWS as f32, follows);
    assert_eq!(window.start, 0);
    assert!(window.end < follows);
    assert!(window.end > 0);
}
