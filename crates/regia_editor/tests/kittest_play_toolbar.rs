// SPDX-License-Identifier: MPL-2.0
//! The pattern for editor panel tests with `egui_kittest` (ADR-14639, book/agents/editor-ui-tests.md):
//! draw a panel in a `Harness`, find a widget through the AccessKit tree by the name a screen reader
//! speaks, click it, step the frame and assert on the state the panel returned.
//!
//! The panel is the play toolbar (`regia_editor::shell::play_buttons`). Each test drives it
//! once at 100 % and once at 200 % interface scale, since the plan's accessibility bar includes
//! the doubled scale and a widget that only works at one scale is a bug.

use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use regia_editor::pie::{PieRequest, PlayMode};

/// What the test keeps between frames: the session state the toolbar is drawn for, and the last
/// request a click produced.
struct Toolbar {
    mode: Option<PlayMode>,
    pressed: Option<PieRequest>,
}

/// A harness that draws the play toolbar at `scale` points per pixel for a session in `mode`.
fn toolbar(mode: Option<PlayMode>, scale: f32) -> Harness<'static, Toolbar> {
    Harness::builder().with_pixels_per_point(scale).build_ui_state(
        |ui, state: &mut Toolbar| {
            ui.horizontal(|ui| {
                if let Some(request) = regia_editor::shell::play_buttons(ui, state.mode) {
                    state.pressed = Some(request);
                }
            });
        },
        Toolbar { mode, pressed: None },
    )
}

fn resume_click_requests_resume(scale: f32) {
    let mut harness = toolbar(Some(PlayMode::Paused), scale);
    // A paused session shows Resume and Step, never Pause.
    assert!(harness.query_by_label("⏸ Pause").is_none());
    assert!(harness.query_by_label("⏭ Step").is_some());

    harness.get_by_label("▶ Resume").click();
    harness.run();
    assert_eq!(harness.state().pressed, Some(PieRequest::Resume));
}

fn idle_toolbar_ignores_stop(scale: f32) {
    let mut harness = toolbar(None, scale);
    // With no session the Stop button is drawn but disabled: a click requests nothing.
    let stop = harness.get_by_label("⏹ Stop");
    assert!(
        stop.accesskit_node().is_disabled(),
        "Stop is disabled with no session"
    );
    stop.click();
    harness.run();
    assert_eq!(harness.state().pressed, None);

    // Play is live and starts a viewport session.
    harness.get_by_label("▶ Play").click();
    harness.run();
    assert!(
        harness.state().pressed.is_some(),
        "Play pressed while idle requests a session"
    );
}

#[test]
fn resume_click_requests_resume_at_100_percent() {
    resume_click_requests_resume(1.0);
}

#[test]
fn resume_click_requests_resume_at_200_percent() {
    resume_click_requests_resume(2.0);
}

#[test]
fn idle_toolbar_ignores_stop_at_100_percent() {
    idle_toolbar_ignores_stop(1.0);
}

#[test]
fn idle_toolbar_ignores_stop_at_200_percent() {
    idle_toolbar_ignores_stop(2.0);
}

#[test]
fn a_session_that_resumes_shows_pause_on_the_next_frame() {
    let mut harness = toolbar(Some(PlayMode::Paused), 2.0);
    harness.get_by_label("▶ Resume").click();
    harness.run();
    assert_eq!(harness.state().pressed, Some(PieRequest::Resume));

    // The editor loop applies the request; the test plays that part, then draws again.
    harness.state_mut().mode = Some(PlayMode::Playing);
    harness.run();
    assert!(harness.query_by_label("▶ Resume").is_none());
    assert!(harness.query_by_label("⏸ Pause").is_some());
}
