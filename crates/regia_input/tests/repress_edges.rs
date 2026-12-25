// SPDX-License-Identifier: MPL-2.0
//! Press edges that a fixed loop slower than the display used to drop, and the frame-level
//! `Triggered` view (ADR-14497).
//!
//! A fixed step compares the binding with the last fixed step's sample. A release followed by a
//! press that both land between two fixed steps (on frames that run no step, or inside one
//! frame's event batch) leaves the key down at both samples, so the second press never reached
//! the simulation. The device layer still records the press edge for that frame, and a `Down` or
//! `Pressed` binding now carries that edge to the next fixed step.
//!
//! Frames are driven with `TimeUpdateStrategy::ManualDuration` against a fixed loop. Nothing here
//! sleeps or reads the wall clock.

use std::time::Duration;

use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_platform::{ButtonState, GamepadButtonChanged, GamepadConnected, KeyboardInput};

/// What the readers count for one watched action.
#[derive(Resource, Default)]
struct Counts {
    /// The action whose edges are counted.
    action: String,
    /// Frames on which `just_pressed_this_frame` was true (`Update`).
    frames: u32,
    /// Fixed steps on which the step-level `just_pressed` was true (`FixedUpdate`).
    steps: u32,
    /// Fixed steps run during the current frame (reset in `First`).
    steps_this_frame: u32,
    /// Fixed steps per frame, one entry per finished frame.
    step_pattern: Vec<u32>,
    /// Per frame: did any fixed step of the frame read the action as `Triggered`.
    step_triggered: Vec<bool>,
    /// Per frame: `triggered_this_frame` as read in `Update`.
    frame_triggered: Vec<bool>,
    /// Per frame: the action's phase as read in `Update`.
    frame_phase_triggered: Vec<bool>,
    /// Scratch: a step of the current frame read the action as `Triggered`.
    triggered_in_steps: bool,
}

fn frame_start(mut counts: ResMut<Counts>) {
    counts.steps_this_frame = 0;
    counts.triggered_in_steps = false;
}

fn step_reader(actions: Res<Actions>, mut counts: ResMut<Counts>) {
    counts.steps_this_frame += 1;
    if actions.just_pressed(&counts.action) {
        counts.steps += 1;
    }
    if actions.triggered(&counts.action) {
        counts.triggered_in_steps = true;
    }
}

fn frame_reader(actions: Res<Actions>, mut counts: ResMut<Counts>) {
    if actions.just_pressed_this_frame(&counts.action) {
        counts.frames += 1;
    }
    let steps = counts.steps_this_frame;
    counts.step_pattern.push(steps);
    let stepped = counts.triggered_in_steps;
    counts.step_triggered.push(stepped);
    let triggered = actions.triggered_this_frame(&counts.action);
    counts.frame_triggered.push(triggered);
    let phase = actions.triggered(&counts.action);
    counts.frame_phase_triggered.push(phase);
}

/// A headless input app: a `fixed_hz` fixed loop, frames of `1 / display_hz` seconds, and the
/// counting readers on `action`.
fn app_at(config: InputConfig, display_hz: f64, fixed_hz: f64, action: &str) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / display_hz,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = fixed_hz;
    app.insert_resource(fixed);
    app.add_plugins(InputPlugin::new(config));
    app.insert_resource(Counts {
        action: action.to_string(),
        ..Counts::default()
    });
    app.add_systems(First, frame_start);
    app.add_systems(Update, frame_reader);
    app.add_systems(FixedUpdate, step_reader.after(InputSet::Evaluation));
    app
}

fn send_key(app: &mut App, name: &str, state: ButtonState) {
    send_key_event(app, name, state, false);
}

fn send_key_event(app: &mut App, name: &str, state: ButtonState, repeat: bool) {
    app.world_mut().write_message(KeyboardInput {
        window: Entity::PLACEHOLDER,
        physical_key: name.to_string(),
        logical_key: name.to_string(),
        state,
        repeat,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

fn pad_button(app: &mut App, button: GamepadButton, value: f32) {
    app.world_mut().write_message(GamepadButtonChanged {
        device: 1,
        button,
        state: if value > 0.5 {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        },
        value,
    });
}

fn connect_pad(app: &mut App) {
    app.world_mut().write_message(GamepadConnected {
        device: 1,
        name: "Test Pad".into(),
    });
    app.update();
}

fn counts(app: &App) -> &Counts {
    app.world().resource::<Counts>()
}

fn jump_on(source: InputSource) -> InputConfig {
    InputConfig::new()
        .action("Jump", ActionKind::Button)
        .binding(Binding::new("Jump", source))
}

/// Runs frames until the next frame is known to run no fixed step, using a probe app driven with
/// the same frame time (the step pattern depends only on the frame time and the fixed rate).
/// Returns how many frames were run.
fn advance_to_banked_frames(app: &mut App, display_hz: f64, fixed_hz: f64, run: usize) -> usize {
    let mut probe = app_at(InputConfig::new(), display_hz, fixed_hz, "none");
    let already = counts(app).step_pattern.len();
    for _ in 0..already + 64 {
        probe.update();
    }
    let pattern = counts(&probe).step_pattern.clone();
    let start = (already..pattern.len() - run)
        .find(|&f| pattern[f..f + run].iter().all(|&s| s == 0))
        .expect("the display rate leaves runs of frames with no fixed step");
    for _ in already..start {
        app.update();
    }
    start - already
}

/// 144 Hz display over a 60 Hz fixed loop: press, release on a frame that runs no fixed step,
/// press again on the next stepless frame. The simulation must see two presses, and the
/// frame-level view must report each once.
#[test]
fn a_press_after_a_release_on_a_stepless_frame_reaches_the_fixed_steps() {
    for (display_hz, fixed_hz) in [(144.0, 60.0), (240.0, 60.0), (430.0, 60.0)] {
        let mut app = app_at(jump_on(InputSource::key("KeyA")), display_hz, fixed_hz, "Jump");
        send_key(&mut app, "KeyA", ButtonState::Pressed);
        for _ in 0..12 {
            app.update();
        }
        advance_to_banked_frames(&mut app, display_hz, fixed_hz, 2);
        send_key(&mut app, "KeyA", ButtonState::Released);
        app.update(); // stepless frame: only the zero-step fallback sees the release
        send_key(&mut app, "KeyA", ButtonState::Pressed);
        app.update(); // stepless frame: the key is down again before any fixed step runs
        for _ in 0..12 {
            app.update();
        }
        let c = counts(&app);
        assert_eq!(
            c.steps, 2,
            "{display_hz} Hz display / {fixed_hz} Hz fixed: press, release on a stepless frame, \
             press again must reach the fixed steps as two presses"
        );
        assert_eq!(c.frames, 2, "{display_hz} Hz: two frame-level presses");
    }
}

/// The same release and press, but the second press lands on the frame that runs the step.
#[test]
fn a_press_on_the_stepped_frame_after_a_stepless_release_reaches_the_step() {
    let (display_hz, fixed_hz) = (144.0, 60.0);
    let mut app = app_at(jump_on(InputSource::key("KeyA")), display_hz, fixed_hz, "Jump");
    send_key(&mut app, "KeyA", ButtonState::Pressed);
    for _ in 0..12 {
        app.update();
    }
    // Find a stepless frame followed by a stepped one.
    let mut probe = app_at(InputConfig::new(), display_hz, fixed_hz, "none");
    for _ in 0..80 {
        probe.update();
    }
    let pattern = counts(&probe).step_pattern.clone();
    let start = (12..pattern.len() - 1)
        .find(|&f| pattern[f] == 0 && pattern[f + 1] > 0)
        .expect("a stepless frame before a stepped one");
    for _ in 12..start {
        app.update();
    }
    send_key(&mut app, "KeyA", ButtonState::Released);
    app.update();
    send_key(&mut app, "KeyA", ButtonState::Pressed);
    app.update();
    for _ in 0..12 {
        app.update();
    }
    let c = counts(&app);
    assert_eq!(c.steps, 2, "the step on the re-press frame sees the second press");
    assert_eq!(c.frames, 2, "two frame-level presses");
}

/// A release and a press inside one frame's batch is a press edge: for the step that runs on the
/// frame, and on a stepless frame for the frame-level view and the next step.
#[test]
fn a_release_and_press_in_one_frame_is_a_press_edge() {
    for (display_hz, fixed_hz) in [(60.0, 60.0), (30.0, 60.0), (144.0, 60.0), (240.0, 60.0)] {
        let mut app = app_at(jump_on(InputSource::key("KeyA")), display_hz, fixed_hz, "Jump");
        send_key(&mut app, "KeyA", ButtonState::Pressed);
        for _ in 0..12 {
            app.update();
        }
        send_key(&mut app, "KeyA", ButtonState::Released);
        send_key(&mut app, "KeyA", ButtonState::Pressed);
        for _ in 0..12 {
            app.update();
        }
        let c = counts(&app);
        assert_eq!(
            (c.frames, c.steps),
            (2, 2),
            "{display_hz} Hz display / {fixed_hz} Hz fixed: release+press in one frame is a second \
             press for the frame-level view and the fixed steps"
        );
    }
}

/// The same batch on a digital gamepad button: 1.0, then 0.0 and 1.0 in one frame.
#[test]
fn a_pad_release_and_press_in_one_frame_is_a_press_edge() {
    for display_hz in [60.0, 144.0] {
        let mut app = app_at(
            jump_on(InputSource::gamepad_button(GamepadButton::South)),
            display_hz,
            60.0,
            "Jump",
        );
        connect_pad(&mut app);
        pad_button(&mut app, GamepadButton::South, 1.0);
        for _ in 0..12 {
            app.update();
        }
        pad_button(&mut app, GamepadButton::South, 0.0);
        pad_button(&mut app, GamepadButton::South, 1.0);
        for _ in 0..12 {
            app.update();
        }
        let c = counts(&app);
        assert_eq!((c.frames, c.steps), (2, 2), "{display_hz} Hz: two pad presses");
    }
}

/// An analog trigger pulled to 1.0 and eased back to 0.25 inside one frame crossed the press
/// threshold: the frame reads as a press, and the next frame reads the settled 0.25 (released).
#[test]
fn an_analog_trigger_peak_inside_one_frame_is_a_press() {
    for display_hz in [60.0, 144.0] {
        let mut app = app_at(
            jump_on(InputSource::gamepad_button(GamepadButton::RightTrigger)),
            display_hz,
            60.0,
            "Jump",
        );
        connect_pad(&mut app);
        pad_button(&mut app, GamepadButton::RightTrigger, 0.0);
        app.update();
        pad_button(&mut app, GamepadButton::RightTrigger, 1.0);
        pad_button(&mut app, GamepadButton::RightTrigger, 0.25);
        app.update();
        assert!(
            app.world().resource::<Actions>().just_pressed_this_frame("Jump"),
            "{display_hz} Hz: 0.0 -> 1.0 -> 0.25 in one frame is a press on that frame"
        );
        for _ in 0..8 {
            app.update();
        }
        let c = counts(&app);
        assert_eq!(
            (c.frames, c.steps),
            (1, 1),
            "{display_hz} Hz: one press, seen by one step"
        );
        assert!(
            !app.world().resource::<Actions>().pressed("Jump"),
            "the settled 0.25 is under the press threshold"
        );
    }
}

/// A `Hold` that completes on the first of two fixed steps in one frame (30 Hz display, 60 Hz
/// fixed) has left `Triggered` by the frame's end, so `Update` cannot see it through the phase.
/// `triggered_this_frame` reports it on exactly that frame.
#[test]
fn a_hold_completing_on_a_two_step_frame_is_triggered_this_frame() {
    let mut first_step_cases = 0;
    for steps_to_fire in 10..14u32 {
        let threshold = steps_to_fire as f32 / 60.0 - 0.001;
        let config = InputConfig::new()
            .action("Charge", ActionKind::Button)
            .binding(Binding::new("Charge", InputSource::key("KeyH")).with_trigger(Trigger::Hold(threshold)));
        let mut app = app_at(config, 30.0, 60.0, "Charge");
        // The first frames carry no elapsed time yet: run until a frame runs two steps.
        for _ in 0..8 {
            app.update();
            if counts(&app).step_pattern.last() == Some(&2) {
                break;
            }
        }
        let pressed_at = counts(&app).step_pattern.len();
        send_key(&mut app, "KeyH", ButtonState::Pressed);
        for _ in 0..20 {
            app.update();
        }
        let c = counts(&app);
        assert!(
            c.step_pattern[pressed_at..].iter().all(|&s| s == 2),
            "every 30 Hz frame after start-up runs two steps"
        );
        let fired: Vec<usize> = (0..c.step_triggered.len())
            .filter(|&f| c.step_triggered[f])
            .collect();
        assert_eq!(fired.len(), 1, "Hold({threshold}) fires on one step");
        let reported: Vec<usize> = (0..c.frame_triggered.len())
            .filter(|&f| c.frame_triggered[f])
            .collect();
        assert_eq!(
            reported, fired,
            "Hold({threshold}): triggered_this_frame on exactly the frame whose step fired"
        );
        if !c.frame_phase_triggered[fired[0]] {
            first_step_cases += 1;
        }
    }
    assert!(
        first_step_cases > 0,
        "at least one threshold fires on the first of the frame's two steps"
    );
}

/// `triggered_this_frame` is one frame per `Tap` at every display rate: a tap released on a
/// stepless frame is reported by the fallback on that frame, and the fixed step that later sees
/// the same tap does not report it again.
#[test]
fn one_tap_is_one_triggered_frame_at_every_display_rate() {
    for display_hz in [30.0, 60.0, 144.0, 240.0, 430.0] {
        let config = InputConfig::new()
            .action("Use", ActionKind::Button)
            .binding(Binding::new("Use", InputSource::key("KeyE")).with_trigger(Trigger::Tap(0.5)));
        let mut app = app_at(config, display_hz, 60.0, "Use");
        let hold = (display_hz / 60.0).ceil() as usize + 2;
        for tap in 0..5 {
            send_key(&mut app, "KeyE", ButtonState::Pressed);
            for _ in 0..hold {
                app.update();
            }
            send_key(&mut app, "KeyE", ButtonState::Released);
            for _ in 0..hold + tap {
                app.update();
            }
        }
        let c = counts(&app);
        let frames = c.frame_triggered.iter().filter(|&&t| t).count();
        assert_eq!(frames, 5, "{display_hz} Hz: five taps are five triggered frames");
    }
}

/// A key held without a break, with OS auto-repeat, is one press.
#[test]
fn os_key_repeat_is_not_a_press_edge() {
    let mut app = app_at(jump_on(InputSource::key("KeyA")), 144.0, 60.0, "Jump");
    send_key(&mut app, "KeyA", ButtonState::Pressed);
    for frame in 0..40 {
        if frame % 3 == 0 {
            send_key_event(&mut app, "KeyA", ButtonState::Pressed, true);
        }
        app.update();
    }
    let c = counts(&app);
    assert_eq!((c.frames, c.steps), (1, 1), "auto-repeat keeps one press");
}

/// A sibling `Down` binding held without a break keeps the action held: re-pressing the other
/// key inside one frame does not start the action again.
#[test]
fn a_held_sibling_suppresses_the_re_press_restart() {
    let config = InputConfig::new()
        .action("Jump", ActionKind::Button)
        .binding(Binding::new("Jump", InputSource::key("KeyA")))
        .binding(Binding::new("Jump", InputSource::key("KeyB")));
    for display_hz in [60.0, 144.0] {
        let mut app = app_at(config.clone(), display_hz, 60.0, "Jump");
        send_key(&mut app, "KeyB", ButtonState::Pressed);
        send_key(&mut app, "KeyA", ButtonState::Pressed);
        for _ in 0..12 {
            app.update();
        }
        send_key(&mut app, "KeyA", ButtonState::Released);
        send_key(&mut app, "KeyA", ButtonState::Pressed);
        for _ in 0..12 {
            app.update();
        }
        let c = counts(&app);
        assert_eq!(
            (c.frames, c.steps),
            (1, 1),
            "{display_hz} Hz: KeyB held throughout keeps one press"
        );
    }
}

/// A release and press inside one frame must not restart a `Hold` binding's timer: the fixed
/// steps never saw the key up, so the `Hold` fires on the same step as for a key held without a
/// break.
#[test]
fn a_release_and_press_in_one_frame_keeps_the_hold_timer() {
    #[derive(Resource, Default)]
    struct Fired(Option<u32>, u32);
    fn record(actions: Res<Actions>, mut fired: ResMut<Fired>) {
        fired.1 += 1;
        if fired.0.is_none() && actions.triggered("Charge") {
            fired.0 = Some(fired.1);
        }
    }
    let run = |blip: bool| {
        let config = InputConfig::new()
            .action("Charge", ActionKind::Button)
            .binding(Binding::new("Charge", InputSource::key("KeyH")).with_trigger(Trigger::Hold(0.5)));
        let mut app = app_at(config, 144.0, 60.0, "Charge");
        app.init_resource::<Fired>();
        app.add_systems(FixedUpdate, record.after(InputSet::Evaluation));
        send_key(&mut app, "KeyH", ButtonState::Pressed);
        for frame in 0..144 {
            if blip && frame == 20 {
                send_key(&mut app, "KeyH", ButtonState::Released);
                send_key(&mut app, "KeyH", ButtonState::Pressed);
            }
            app.update();
        }
        app.world().resource::<Fired>().0
    };
    let steady = run(false);
    assert!(steady.is_some(), "Hold(0.5) fires within one second");
    assert_eq!(
        run(true),
        steady,
        "a release the fixed steps never saw keeps the hold time"
    );
}

/// Two full down edges banked inside one fixed step both reach that step.
///
/// Four render frames per fixed step: a 1 Hz fixed loop and 250 ms frames, so the durations
/// divide evenly and the stepped frames are 4, 8 and 12. The key goes down on frame 6, up on
/// frame 7, down on frame 8 and up on frame 12. Frames 6 and 7 run no step, so the completed
/// tap and the new down both sit in the gap since the step on frame 4. The frame-level press
/// view must name frames 6 and 8. A single banked press is still reported on one frame only
/// (the other tests in this file).
#[test]
fn two_down_edges_inside_one_fixed_step_report_both_presses() {
    let mut app = app_at(jump_on(InputSource::key("KeyA")), 4.0, 1.0, "Jump");
    let mut press_frames = Vec::new();
    let mut step_presses: Vec<(u64, Vec<u64>)> = Vec::new();
    for frame in 1u64..=12 {
        match frame {
            6 => send_key(&mut app, "KeyA", ButtonState::Pressed),
            7 => send_key(&mut app, "KeyA", ButtonState::Released),
            8 => send_key(&mut app, "KeyA", ButtonState::Pressed),
            12 => send_key(&mut app, "KeyA", ButtonState::Released),
            _ => {}
        }
        app.update();
        assert_eq!(
            app.world().resource::<Time>().frame_count(),
            frame,
            "manual frames are numbered from 1"
        );
        if app.world().resource::<Actions>().just_pressed_this_frame("Jump") {
            press_frames.push(frame);
        }
        let delivered = app
            .world()
            .resource::<Actions>()
            .fixed_press_frames("Jump")
            .to_vec();
        if !delivered.is_empty() {
            step_presses.push((frame, delivered));
        }
    }
    assert_eq!(
        counts(&app).step_pattern,
        vec![0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 1],
        "exactly four render frames per fixed step"
    );
    assert_eq!(
        press_frames,
        vec![6, 8],
        "both down edges inside the step are presses; a banked tap must not hide the down on the step frame"
    );
    assert_eq!(
        step_presses,
        vec![(8, vec![6, 8])],
        "the fixed step on frame 8 delivers both device down edges"
    );
}
