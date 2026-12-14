// SPDX-License-Identifier: MPL-2.0
//! Spec 36 § 8.2 (SP-25): subtitles driven from game time (`FixedUpdate`), honoring pause,
//! suspend, and `Time::time_scale`.
//!
//! No wall-clock waits or sleeps: fixed manual frame steps only.

use std::time::Duration;

use regia_app::caption::{
    CaptionIds, CaptionKind, CaptionPiece, CaptionSource, CaptionStart, CaptionText, CaptionTime,
};
use regia_app::prelude::*;
use regia_ui::captions::{CaptionBoard, CaptionPlugin};
use regia_ui::{SubtitleLine, SubtitleQueue, UiPlugin};

const STEP: Duration = Duration::from_micros(16_667); // ~1/60 s

fn ui_app() -> App {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, UiPlugin::code_only()));
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(STEP));
    app
}

fn step_n(app: &mut App, n: usize) {
    for _ in 0..n {
        app.update();
    }
}

/// SP-25: a paused game (`Time::paused = true`) does not advance `SubtitleQueue`, and unpausing
/// advances it by game `dt` (`FixedUpdate`), showing and expiring queued lines at the right times.
#[test]
fn subtitle_queue_pauses_and_advances_from_game_time() {
    let mut app = ui_app();
    // Run startup + first frame so schedules are warm.
    app.world_mut().resource_mut::<Time>().paused = true;
    app.update();

    let id = app
        .world_mut()
        .resource_mut::<SubtitleQueue>()
        .push(SubtitleLine::new("Narrator", "Hold position.", 0.25, 0.5))
        .expect("push subtitle");

    // 60 paused frames (~1 s of wall frames): game dt is 0, so the queue must not advance.
    step_n(&mut app, 60);
    {
        let q = app.world().resource::<SubtitleQueue>();
        assert_eq!(q.now(), 0.0, "paused game must not advance SubtitleQueue");
        assert!(
            q.visible().is_empty(),
            "line starting at 0.25s must not show while paused"
        );
        assert_eq!(q.len(), 1, "queued line stays pending while paused");
    }

    // Unpause and advance ~0.5 s (30 fixed steps at 60 Hz): line starts at 0.25 s and ends at 0.75 s.
    app.world_mut().resource_mut::<Time>().paused = false;
    step_n(&mut app, 30);
    let mid_time = {
        let q = app.world().resource::<SubtitleQueue>();
        let t = q.now();
        assert!(
            (0.45..=0.55).contains(&t),
            "unpaused game should advance SubtitleQueue by ~0.5s of game time (got {t})"
        );
        let vis = q.visible();
        assert_eq!(vis.len(), 1, "line should be visible at t={t}");
        assert_eq!(vis[0].0, id);
        assert_eq!(vis[0].1.text, "Hold position.");
        t
    };

    // Pause again mid-line for 60 frames: the line must remain visible and not expire.
    app.world_mut().resource_mut::<Time>().paused = true;
    step_n(&mut app, 60);
    {
        let q = app.world().resource::<SubtitleQueue>();
        assert!(
            (q.now() - mid_time).abs() < 1e-9,
            "re-pausing must freeze SubtitleQueue at {mid_time} (got {})",
            q.now()
        );
        assert_eq!(q.visible().len(), 1, "active line must stay visible while paused");
    }

    // Unpause and advance another ~0.5 s (past 0.75 s): the line expires and is dropped.
    app.world_mut().resource_mut::<Time>().paused = false;
    step_n(&mut app, 30);
    {
        let q = app.world().resource::<SubtitleQueue>();
        assert!(
            q.now() >= 0.9,
            "queue should have advanced past expiry (got {})",
            q.now()
        );
        assert!(q.visible().is_empty(), "expired line must be hidden");
        assert!(q.is_empty(), "expired line must be removed from queue");
    }
}

/// SP-25: `Time::time_scale` scales `SubtitleQueue` advancement proportionally (half speed,
/// double speed, and zero speed), and `Time::set_suspended(true)` also freezes it.
#[test]
fn subtitle_queue_honors_time_scale_and_suspend() {
    let mut app = ui_app();
    app.world_mut().resource_mut::<Time>().paused = true;
    app.update();

    app.world_mut().resource_mut::<Time>().paused = false;
    app.world_mut().resource_mut::<Time>().time_scale = 0.5;
    step_n(&mut app, 60); // 60 frames * 16.667 ms * 0.5 ~= 0.5 s
    let t_half = app.world().resource::<SubtitleQueue>().now();
    assert!(
        (0.45..=0.55).contains(&t_half),
        "at time_scale=0.5, 60 frames (~1s) should advance subtitles by ~0.5s (got {t_half})"
    );

    app.world_mut().resource_mut::<Time>().time_scale = 2.0;
    step_n(&mut app, 30); // 30 frames * 16.667 ms * 2.0 ~= 1.0 s
    let dt_double = app.world().resource::<SubtitleQueue>().now() - t_half;
    assert!(
        (0.90..=1.10).contains(&dt_double),
        "at time_scale=2.0, 30 frames (~0.5s) should advance subtitles by ~1.0s (got {dt_double})"
    );

    let before_zero = app.world().resource::<SubtitleQueue>().now();
    app.world_mut().resource_mut::<Time>().time_scale = 0.0;
    step_n(&mut app, 30);
    assert!(
        (app.world().resource::<SubtitleQueue>().now() - before_zero).abs() < 1e-9,
        "time_scale=0.0 must not advance SubtitleQueue"
    );

    app.world_mut().resource_mut::<Time>().time_scale = 1.0;
    app.world_mut().resource_mut::<Time>().set_suspended(true);
    step_n(&mut app, 30);
    assert!(
        (app.world().resource::<SubtitleQueue>().now() - before_zero).abs() < 1e-9,
        "suspended app must not advance SubtitleQueue"
    );
}

/// SP-25: `CaptionPlugin` (`CaptionBoard`) also tracks game simulation time across pause and
/// `Time::time_scale`.
#[test]
fn caption_board_honors_pause_and_time_scale() {
    let mut app = App::new();
    app.add_plugins((MinimalPlugins, CaptionPlugin));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(STEP));
    app.world_mut().resource_mut::<Time>().paused = true;
    app.update();

    let id = app.world_mut().resource_mut::<CaptionIds>().next_id();
    app.world_mut().write_message(CaptionStart {
        id,
        source: CaptionSource::Game("test".into()),
        kind: CaptionKind::Speech,
        locale: "en".into(),
        pieces: vec![CaptionPiece {
            offset_us: 0,
            text: CaptionText::Literal("Copy that.".into()),
        }],
        speaker: Some("Lead".into()),
        priority: 1,
        start: CaptionTime::AtMicros(0),
        planned_us: 1_000_000,
        keep_breaks: false,
        hint: Default::default(),
    });
    // Still paused: clock stays 0.
    step_n(&mut app, 30);
    assert_eq!(app.world().resource::<CaptionBoard>().clock_us(), 0);

    // Half speed: 30 frames (~0.5 s) advances ~250 ms.
    app.world_mut().resource_mut::<Time>().paused = false;
    app.world_mut().resource_mut::<Time>().time_scale = 0.5;
    step_n(&mut app, 30);
    let half_us = app.world().resource::<CaptionBoard>().clock_us();
    assert!(
        (200_000..=300_000).contains(&half_us),
        "caption clock at time_scale=0.5 should advance ~250_000 us (got {half_us})"
    );

    // Double speed: 30 frames (~0.5 s) advances ~1_000_000 us.
    app.world_mut().resource_mut::<Time>().time_scale = 2.0;
    step_n(&mut app, 30);
    let delta_us = app.world().resource::<CaptionBoard>().clock_us() - half_us;
    assert!(
        (900_000..=1_100_000).contains(&delta_us),
        "caption clock at time_scale=2.0 should advance ~1_000_000 us (got {delta_us})"
    );
}
