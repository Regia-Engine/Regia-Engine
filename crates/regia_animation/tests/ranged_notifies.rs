// SPDX-License-Identifier: MPL-2.0
//! Ranged clip notifies (ANI-06): begin, tick and end events, the pairing rule, loop laps,
//! big steps, reverse playback, the active-window cap and interrupted ends through the plugin.

use std::sync::Arc;
use std::time::Duration;

use regia_animation::clip::{AnimationClip, ClipStep, Notify};
use regia_animation::components::spawn_skeleton;
use regia_animation::events::AnimNotifyWindow;
use regia_animation::notify_window::{
    FiredWindow, MAX_ACTIVE_WINDOWS, NotifyWindowPhase, NotifyWindowTracker, WindowEvent,
    window_events_in_step,
};
use regia_animation::prelude::*;
use regia_animation::skeleton::LocalBind;
use regia_app::prelude::*;
use regia_scene::Transform;

const HZ30: f32 = 1.0 / 30.0;

fn ranged(time: f32, duration: f32, name: &str) -> Notify {
    Notify {
        time,
        name: name.into(),
        payload: None,
        duration: Some(duration),
    }
}

fn clip_with(duration: f32, notifies: Vec<Notify>) -> AnimationClip {
    let mut clip = AnimationClip::empty("clip", duration);
    clip.notifies = notifies;
    clip
}

/// Phases of `clip`'s windows over consecutive steps of `delta` from `start`, `frames` times.
fn run(clip: &AnimationClip, start: f32, delta: f32, frames: usize, looping: bool) -> Vec<WindowEvent> {
    let mut active = Vec::new();
    let mut out = Vec::new();
    let mut time = start;
    for frame in 0..frames {
        let step = ClipStep::advance(time, delta, clip.duration, looping);
        window_events_in_step(clip, &step, frame == 0, &mut active, &mut out);
        time = step.time;
    }
    out
}

fn is_begin(e: &WindowEvent) -> bool {
    e.phase == NotifyWindowPhase::Begin
}

fn is_end(e: &WindowEvent, interrupted: bool) -> bool {
    e.phase == NotifyWindowPhase::End { interrupted }
}

fn progress(e: &WindowEvent) -> Option<f32> {
    match e.phase {
        NotifyWindowPhase::Tick { progress, .. } => Some(progress),
        _ => None,
    }
}

/// Every window's events alternate begin (ticks) end, and every begin has its end.
fn assert_paired(events: &[FiredWindow]) {
    let mut open: Vec<(String, u32)> = Vec::new();
    for e in events {
        let key = (e.clip.clone(), e.index);
        match e.phase {
            NotifyWindowPhase::Begin => {
                assert!(!open.contains(&key), "second begin without an end: {e:?}");
                open.push(key);
            }
            NotifyWindowPhase::Tick { progress, .. } => {
                assert!(open.contains(&key), "tick outside a window: {e:?}");
                assert!((0.0..=1.0).contains(&progress), "{e:?}");
            }
            NotifyWindowPhase::End { .. } => {
                let at = open.iter().position(|k| *k == key);
                assert!(at.is_some(), "end without a begin: {e:?}");
                if let Some(at) = at {
                    open.remove(at);
                }
            }
        }
    }
    assert!(open.is_empty(), "windows left open: {open:?}");
}

#[test]
fn forward_window_begins_ticks_and_ends_once() {
    let clip = clip_with(1.0, vec![ranged(0.2, 0.3, "swing")]);
    let events = run(&clip, 0.0, HZ30, 40, false);
    let begins = events.iter().filter(|e| is_begin(e)).count();
    let ends: Vec<&WindowEvent> = events
        .iter()
        .filter(|e| matches!(e.phase, NotifyWindowPhase::End { .. }))
        .collect();
    assert_eq!(begins, 1);
    assert_eq!(ends.len(), 1);
    assert!(is_end(ends[0], false), "{events:?}");
    let ticks: Vec<f32> = events.iter().filter_map(progress).collect();
    assert!(ticks.len() >= 8, "{ticks:?}");
    assert!(
        ticks[0] < HZ30 / 0.3 + 1e-4,
        "first tick starts near 0: {ticks:?}"
    );
    assert!(ticks.windows(2).all(|w| w[1] >= w[0]), "monotone: {ticks:?}");
    let begin = events.iter().position(is_begin).unwrap_or(usize::MAX);
    let end = events.iter().position(|e| is_end(e, false)).unwrap_or(0);
    assert!(begin < end);
    assert!(events[begin + 1..end].iter().all(|e| progress(e).is_some()));
}

#[test]
fn a_step_over_the_whole_window_begins_and_ends_without_a_tick() {
    let clip = clip_with(1.0, vec![ranged(0.2, 0.3, "swing")]);
    let mut active = Vec::new();
    let mut out = Vec::new();
    let step = ClipStep {
        prev: 0.1,
        time: 0.9,
        loops: 0,
    };
    window_events_in_step(&clip, &step, false, &mut active, &mut out);
    assert_eq!(out.len(), 2, "{out:?}");
    assert!(is_begin(&out[0]));
    assert!(is_end(&out[1], false));
    assert!(active.is_empty());
}

#[test]
fn a_looping_window_ends_then_begins_once_per_lap() {
    let clip = clip_with(1.0, vec![ranged(0.8, 0.2, "trail")]);
    let events = run(&clip, 0.0, HZ30, 150, true);
    let edges: Vec<bool> = events
        .iter()
        .filter_map(|e| match e.phase {
            NotifyWindowPhase::Begin => Some(true),
            NotifyWindowPhase::End { interrupted } => {
                assert!(!interrupted, "{e:?}");
                Some(false)
            }
            NotifyWindowPhase::Tick { .. } => None,
        })
        .collect();
    assert_eq!(edges.len(), 10, "5 laps, one begin and one end each: {edges:?}");
    assert!(edges.chunks(2).all(|pair| pair == [true, false]), "{edges:?}");
}

#[test]
fn a_step_over_several_laps_fires_each_lap_in_order() {
    let clip = clip_with(1.0, vec![ranged(0.25, 0.5, "lap")]);
    let mut active = Vec::new();
    let mut out = Vec::new();
    let step = ClipStep::advance(0.1, 2.0, 1.0, true);
    window_events_in_step(&clip, &step, false, &mut active, &mut out);
    let phases: Vec<&str> = out.iter().map(|e| e.phase.name()).collect();
    assert_eq!(phases, ["begin", "end", "begin", "end"], "{out:?}");
}

#[test]
fn reverse_playback_begins_at_the_end_edge_and_progress_falls() {
    let clip = clip_with(1.0, vec![ranged(0.2, 0.3, "swing")]);
    let events = run(&clip, 1.0, -HZ30, 40, false);
    assert_eq!(events.iter().filter(|e| is_begin(e)).count(), 1);
    assert_eq!(events.iter().filter(|e| is_end(e, false)).count(), 1);
    let ticks: Vec<f32> = events.iter().filter_map(progress).collect();
    assert!(ticks.len() >= 8, "{ticks:?}");
    assert!(ticks[0] > 1.0 - HZ30 / 0.3 - 1e-4, "starts near 1: {ticks:?}");
    assert!(ticks.windows(2).all(|w| w[1] <= w[0]), "falling: {ticks:?}");
}

#[test]
fn jumping_out_of_an_active_window_ends_it_interrupted() {
    let clip = clip_with(1.0, vec![ranged(0.2, 0.3, "swing")]);
    let mut active = Vec::new();
    let mut out = Vec::new();
    let into = ClipStep {
        prev: 0.1,
        time: 0.3,
        loops: 0,
    };
    window_events_in_step(&clip, &into, false, &mut active, &mut out);
    assert_eq!(active, [0]);
    out.clear();
    // The playhead was moved to 0.8 between evaluations.
    let after_seek = ClipStep {
        prev: 0.8,
        time: 0.83,
        loops: 0,
    };
    window_events_in_step(&clip, &after_seek, false, &mut active, &mut out);
    assert_eq!(out.len(), 1, "{out:?}");
    assert!(is_end(&out[0], true));
    assert!(active.is_empty());
}

#[test]
fn instant_and_degenerate_notifies_open_no_window() {
    let clip = clip_with(
        1.0,
        vec![
            Notify {
                time: 0.3,
                name: "step".into(),
                payload: None,
                duration: None,
            },
            ranged(0.4, 0.0, "zero"),
            ranged(0.5, 1e-12, "tiny"),
            ranged(0.6, f32::NAN, "nan"),
        ],
    );
    assert!(run(&clip, 0.0, HZ30, 40, false).is_empty());
}

fn step(prev: f32, time: f32) -> ClipStep {
    ClipStep { prev, time, loops: 0 }
}

#[test]
fn a_quiet_or_unevaluated_clip_ends_its_windows_interrupted() {
    let clip = clip_with(1.0, vec![ranged(0.2, 0.3, "swing")]);
    let mut tracker = NotifyWindowTracker::default();
    let mut out = Vec::new();
    let mut slot = 0;

    // Weight under the notify threshold.
    tracker.step_clip(&clip, &mut slot, &step(0.1, 0.3), false, true, &mut out);
    tracker.finish(&mut out);
    assert_eq!(tracker.active_count(), 1);
    tracker.step_clip(&clip, &mut slot, &step(0.3, 0.33), false, false, &mut out);
    tracker.finish(&mut out);
    assert_eq!(tracker.active_count(), 0);
    assert_eq!(
        out.last().map(|e| e.phase),
        Some(NotifyWindowPhase::End { interrupted: true })
    );

    // Heard again while still inside: a new window opens.
    tracker.step_clip(&clip, &mut slot, &step(0.33, 0.36), false, true, &mut out);
    tracker.finish(&mut out);
    assert_eq!(tracker.active_count(), 1);

    // The state holding the clip was left: the instance is not evaluated any more.
    tracker.finish(&mut out);
    assert_eq!(tracker.active_count(), 0);
    assert_eq!(
        out.last().map(|e| e.phase),
        Some(NotifyWindowPhase::End { interrupted: true })
    );
    assert_paired(&out);
}

#[test]
fn a_replaced_clip_ends_the_old_clips_windows() {
    let old = clip_with(1.0, vec![ranged(0.2, 0.3, "swing")]);
    let new = clip_with(1.0, vec![ranged(0.2, 0.3, "swing")]);
    let mut tracker = NotifyWindowTracker::default();
    let mut out = Vec::new();
    let mut slot = 0;
    tracker.step_clip(&old, &mut slot, &step(0.1, 0.3), false, true, &mut out);
    tracker.finish(&mut out);
    tracker.step_clip(&new, &mut slot, &step(0.3, 0.33), false, true, &mut out);
    tracker.finish(&mut out);
    let phases: Vec<&str> = out.iter().map(|e| e.phase.name()).collect();
    assert_eq!(phases, ["begin", "tick", "end", "begin", "tick"], "{out:?}");
    assert_eq!(out[2].phase, NotifyWindowPhase::End { interrupted: true });
    tracker.end_all(&mut out);
    assert_paired(&out);
}

#[test]
fn the_active_window_cap_ends_the_oldest_interrupted() {
    let notifies = (0..MAX_ACTIVE_WINDOWS + 6)
        .map(|i| ranged(0.1 + i as f32 * 1e-3, 0.5, "many"))
        .collect();
    let clip = clip_with(1.0, notifies);
    let mut tracker = NotifyWindowTracker::default();
    let mut out = Vec::new();
    let mut slot = 0;
    tracker.step_clip(&clip, &mut slot, &step(0.0, 0.3), false, true, &mut out);
    tracker.finish(&mut out);
    assert_eq!(tracker.active_count(), MAX_ACTIVE_WINDOWS);
    assert_eq!(tracker.overflows(), 6);
    let interrupted = out
        .iter()
        .filter(|e| e.phase == NotifyWindowPhase::End { interrupted: true })
        .count();
    assert_eq!(interrupted, 6);
    tracker.end_all(&mut out);
    assert_paired(&out);
}

#[test]
fn every_begin_gets_one_end_under_seeks_reversals_and_laps() {
    let clip = clip_with(
        1.0,
        vec![
            ranged(0.0, 0.25, "a"),
            ranged(0.2, 0.6, "b"),
            ranged(0.75, 0.25, "c"),
            ranged(0.5, 0.01, "d"),
        ],
    );
    let mut tracker = NotifyWindowTracker::default();
    let mut out = Vec::new();
    let mut slot = 0;
    let mut time = 0.0f32;
    let mut seed = 0x2545_f491_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        (seed % 10_000) as f32 / 10_000.0
    };
    for frame in 0..2_000 {
        let roll = next();
        if roll < 0.05 {
            time = next();
        }
        let delta = if roll > 0.9 {
            (next() - 0.5) * 5.0
        } else {
            (next() - 0.3) * 0.1
        };
        let looping = frame % 500 < 400;
        let s = ClipStep::advance(time, delta, clip.duration, looping);
        let audible = next() > 0.1;
        tracker.step_clip(&clip, &mut slot, &s, frame == 0, audible, &mut out);
        if next() < 0.02 {
            // The clip instance is replaced by a fresh one (a state left and entered again).
            slot = 0;
        }
        tracker.finish(&mut out);
        time = s.time;
    }
    tracker.end_all(&mut out);
    assert!(out.len() > 100, "the walk crosses windows: {}", out.len());
    assert_paired(&out);
}

// ---- through the animation plugin -----------------------------------------------------------

#[derive(Resource, Default)]
struct SeenWindows(Vec<AnimNotifyWindow>);

fn collect(mut reader: MessageReader<AnimNotifyWindow>, mut seen: ResMut<SeenWindows>) {
    seen.0.extend(reader.read().cloned());
}

fn skeleton() -> Skeleton {
    Skeleton::from_local_bind(vec!["root".into()], vec![None], vec![LocalBind::default()])
        .expect("valid skeleton")
}

fn app_with_rig(clip: AnimationClip) -> (App, Entity) {
    let mut app = App::new();
    app.add_plugins((regia_app::MinimalPlugins, AnimationPlugin));
    app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
        Duration::from_millis(100),
    ));
    app.init_resource::<SeenWindows>();
    app.add_systems(
        Update,
        collect.after(regia_animation::systems::publish_notify_windows),
    );
    app.update();
    let binding = spawn_skeleton(app.world_mut(), Arc::new(skeleton()));
    let rig = app
        .world_mut()
        .spawn((Transform::default(), binding, Animator::single(clip, true)))
        .id();
    (app, rig)
}

fn phases(app: &App) -> Vec<&'static str> {
    app.world()
        .resource::<SeenWindows>()
        .0
        .iter()
        .map(|e| e.phase.name())
        .collect()
}

#[test]
fn plugin_publishes_window_messages_with_clip_and_index() {
    let clip = clip_with(10.0, vec![ranged(0.15, 0.3, "swing")]);
    let (mut app, rig) = app_with_rig(clip);
    for _ in 0..6 {
        app.update();
    }
    let seen = &app.world().resource::<SeenWindows>().0;
    assert!(!seen.is_empty());
    assert!(
        seen.iter()
            .all(|e| e.entity == rig && e.clip == "clip" && e.index == 0 && e.name == "swing")
    );
    assert_eq!(phases(&app).first(), Some(&"begin"));
    assert_eq!(phases(&app).iter().filter(|p| **p == "end").count(), 1);
}

#[test]
fn despawning_a_rig_ends_its_open_windows_interrupted() {
    let clip = clip_with(10.0, vec![ranged(0.05, 5.0, "hold")]);
    let (mut app, rig) = app_with_rig(clip);
    for _ in 0..3 {
        app.update();
    }
    assert_eq!(phases(&app).first(), Some(&"begin"));
    assert!(!phases(&app).contains(&"end"));
    app.world_mut().despawn(rig);
    app.update();
    let seen = &app.world().resource::<SeenWindows>().0;
    let last = seen.last().map(|e| (e.entity, e.phase));
    assert_eq!(last, Some((rig, NotifyWindowPhase::End { interrupted: true })));
}
