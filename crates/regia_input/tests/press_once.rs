// SPDX-License-Identifier: MPL-2.0
//! One tap is one press at every display rate (partner request R94, ADR-11183).
//!
//! On a frame whose fixed loop runs no step, `evaluate_actions_unless_stepped` previews the
//! frame's edges for `Update` readers without consuming them, so the next fixed step still sees
//! the press. Before ADR-11183 that step reported the same press to the frame-level view
//! (`Actions::just_pressed_this_frame`) a second time, on a later frame: one Escape left a match
//! and one Enter opened two screens on 144/240/430 Hz displays over the 60 Hz fixed loop.
//!
//! Every test here drives deterministic frame durations (`TimeUpdateStrategy::ManualDuration`)
//! against a 60 Hz fixed loop and counts two things per tap: frames on which
//! `just_pressed_this_frame` is true (read in `Update`, once per frame), and fixed steps on which
//! the step-level `just_pressed` is true (read in `FixedUpdate`). Both must be exactly one per
//! tap. Nothing here sleeps or reads the wall clock.

use std::time::Duration;

use regia_app::prelude::*;
use regia_input::TouchMouseEmulation;
use regia_input::prelude::*;
use regia_platform::{
    ButtonState, GamepadAxisChanged, GamepadButtonChanged, GamepadConnected, KeyboardInput, TouchInput,
    TouchPhase,
};

/// The display rates every scenario runs at, against the 60 Hz fixed loop.
const DISPLAY_HZ: [f64; 5] = [30.0, 60.0, 144.0, 240.0, 430.0];

/// What the readers count for one watched action.
#[derive(Resource, Default)]
struct Counts {
    /// The action whose edges are counted.
    action: String,
    /// Frames on which `just_pressed_this_frame` was true (`Update`).
    frames: u32,
    /// The frame numbers counted in `frames`, for failure messages.
    frame_numbers: Vec<u64>,
    /// Fixed steps on which the step-level `just_pressed` was true (`FixedUpdate`).
    steps: u32,
}

fn frame_reader(actions: Res<Actions>, time: Res<Time>, mut counts: ResMut<Counts>) {
    if actions.just_pressed_this_frame(&counts.action) {
        counts.frames += 1;
        counts.frame_numbers.push(time.frame_count());
    }
}

fn step_reader(actions: Res<Actions>, mut counts: ResMut<Counts>) {
    if actions.just_pressed(&counts.action) {
        counts.steps += 1;
    }
}

/// A headless input app: a 60 Hz fixed loop, frames of `1 / display_hz` seconds, and the two
/// counting readers on `action`.
fn app_at(config: InputConfig, display_hz: f64, action: &str) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / display_hz,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins(InputPlugin::new(config));
    app.insert_resource(Counts {
        action: action.to_string(),
        ..Counts::default()
    });
    app.add_systems(Update, frame_reader);
    app.add_systems(FixedUpdate, step_reader.after(InputSet::Evaluation));
    app
}

fn send_key(app: &mut App, name: &str, state: ButtonState) {
    app.world_mut().write_message(KeyboardInput {
        window: Entity::PLACEHOLDER,
        physical_key: name.to_string(),
        logical_key: name.to_string(),
        state,
        repeat: false,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

/// Display frames that always contain at least one fixed step (and then some): a tap held this
/// long is seen by the simulation, so the step count must match the tap count.
fn frames_per_step(display_hz: f64) -> usize {
    (display_hz / 60.0).ceil() as usize + 2
}

/// Runs `taps` taps: `press`, hold for `frames_per_step` frames, `release`, then idle for a
/// growing number of frames so every press lands on a different phase of the fixed loop
/// (banked frames and stepped frames alike). Returns the counts.
fn run_taps(
    app: &mut App,
    display_hz: f64,
    taps: usize,
    press: &dyn Fn(&mut App),
    release: &dyn Fn(&mut App),
) -> (u32, u32, Vec<u64>) {
    let hold = frames_per_step(display_hz);
    for tap in 0..taps {
        press(app);
        for _ in 0..hold {
            app.update();
        }
        release(app);
        for _ in 0..hold + tap {
            app.update();
        }
    }
    let counts = app.world().resource::<Counts>();
    (counts.frames, counts.steps, counts.frame_numbers.clone())
}

fn assert_once_per_tap(label: &str, display_hz: f64, taps: usize, got: (u32, u32, Vec<u64>)) {
    let (frames, steps, numbers) = got;
    assert_eq!(
        frames as usize, taps,
        "{label} at {display_hz} Hz display / 60 Hz fixed: {taps} taps must be {taps} frame-level \
         presses (just_pressed_this_frame), got {frames} on frames {numbers:?}"
    );
    assert_eq!(
        steps as usize, taps,
        "{label} at {display_hz} Hz display / 60 Hz fixed: {taps} taps must be {taps} step-level \
         presses (just_pressed in FixedUpdate), got {steps}"
    );
}

/// The partner game repro, as reported: a press written before a stepless frame of a 240 Hz display
/// (a quarter fixed step per frame). The frame-level view reports it on the press frame and
/// never again; the first fixed step still sees it once.
#[test]
fn a_banked_press_is_reported_on_one_frame_only() {
    let config = InputConfig::new()
        .action("Back", ActionKind::Button)
        .binding(Binding::new("Back", InputSource::key("Escape")));
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(
        FixedTime::default().step() / 4,
    ));
    app.add_plugins(InputPlugin::new(config));
    app.insert_resource(Counts {
        action: "Back".into(),
        ..Counts::default()
    });
    app.add_systems(Update, frame_reader);
    app.add_systems(FixedUpdate, step_reader.after(InputSet::Evaluation));
    #[derive(Resource, Default)]
    struct StepsRun(u32);
    app.init_resource::<StepsRun>();
    app.add_systems(
        FixedUpdate,
        (|mut n: ResMut<StepsRun>| n.0 += 1).before(InputSet::Evaluation),
    );

    // Run until a frame that ran a step: the next frames bank a quarter step each.
    for _ in 0..8 {
        let before = app.world().resource::<StepsRun>().0;
        app.update();
        if app.world().resource::<StepsRun>().0 > before {
            break;
        }
    }

    send_key(&mut app, "Escape", ButtonState::Pressed);
    let before = app.world().resource::<StepsRun>().0;
    app.update();
    assert_eq!(
        app.world().resource::<StepsRun>().0,
        before,
        "the press frame is stepless (the repro's precondition)"
    );
    let mut fired_on = Vec::new();
    if app.world().resource::<Actions>().just_pressed_this_frame("Back") {
        fired_on.push(0);
    }
    for frame in 1..12 {
        app.update();
        if app.world().resource::<Actions>().just_pressed_this_frame("Back") {
            fired_on.push(frame);
        }
    }
    assert_eq!(fired_on, vec![0], "reported on the press frame, and only there");
    let counts = app.world().resource::<Counts>();
    assert_eq!(
        fired_on.len(),
        1,
        "one Escape is one frame-level press, got frames {fired_on:?} (counted {:?})",
        counts.frame_numbers
    );
    assert_eq!(
        counts.steps, 1,
        "the fixed loop still sees the banked press exactly once"
    );
}

/// a partner game's name for the behaviour: a keyboard tap at every display rate, the default `Down`
/// trigger (the `Started` edge).
#[test]
fn one_tap_is_one_press_above_the_fixed_rate() {
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Back", ActionKind::Button)
            .binding(Binding::new("Back", InputSource::key("Escape")));
        let mut app = app_at(config, hz, "Back");
        let got = run_taps(
            &mut app,
            hz,
            6,
            &|app| send_key(app, "Escape", ButtonState::Pressed),
            &|app| send_key(app, "Escape", ButtonState::Released),
        );
        assert_once_per_tap("Escape (Down)", hz, 6, got);
    }
}

/// The `Pressed` trigger (a `Triggered` edge) on Enter, the "two screens" report.
#[test]
fn one_tap_is_one_pressed_trigger_at_every_display_rate() {
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Confirm", ActionKind::Button)
            .binding(Binding::new("Confirm", InputSource::key("Enter")).with_trigger(Trigger::Pressed));
        let mut app = app_at(config, hz, "Confirm");
        let got = run_taps(
            &mut app,
            hz,
            6,
            &|app| send_key(app, "Enter", ButtonState::Pressed),
            &|app| send_key(app, "Enter", ButtonState::Released),
        );
        assert_once_per_tap("Enter (Pressed)", hz, 6, got);
    }
}

/// The release edge: a `Released` trigger fires once per tap at every display rate.
#[test]
fn one_tap_is_one_release_at_every_display_rate() {
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Drop", ActionKind::Button)
            .binding(Binding::new("Drop", InputSource::key("KeyG")).with_trigger(Trigger::Released));
        let mut app = app_at(config, hz, "Drop");
        let got = run_taps(
            &mut app,
            hz,
            6,
            &|app| send_key(app, "KeyG", ButtonState::Pressed),
            &|app| send_key(app, "KeyG", ButtonState::Released),
        );
        assert_once_per_tap("KeyG (Released)", hz, 6, got);
    }
}

/// A `Tap` trigger fires on release inside the window: once per tap.
#[test]
fn one_tap_is_one_tap_trigger_at_every_display_rate() {
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Dash", ActionKind::Button)
            .binding(Binding::new("Dash", InputSource::key("KeyQ")).with_trigger(Trigger::Tap(1.0)));
        let mut app = app_at(config, hz, "Dash");
        // A Tap reports `Started` on the press and `Triggered` on the release: two edges per tap.
        let got = run_taps(
            &mut app,
            hz,
            5,
            &|app| send_key(app, "KeyQ", ButtonState::Pressed),
            &|app| send_key(app, "KeyQ", ButtonState::Released),
        );
        let (frames, steps, numbers) = got;
        assert_eq!(
            (frames, steps),
            (10, 10),
            "Tap at {hz} Hz: one Started and one Triggered per tap, on one frame and one step each \
             (frames {numbers:?})"
        );
    }
}

/// An analog trigger past its threshold (an `Axis1D` action on a gamepad axis) and a gamepad
/// button: each pull is one press.
#[test]
fn gamepad_button_and_axis_presses_are_once_per_pull() {
    fn pad_button(app: &mut App, value: f32) {
        app.world_mut().write_message(GamepadButtonChanged {
            device: 1,
            button: GamepadButton::South,
            state: if value > 0.5 {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            },
            value,
        });
    }
    fn pad_axis(app: &mut App, value: f32) {
        app.world_mut().write_message(GamepadAxisChanged {
            device: 1,
            axis: GamepadAxis::RightTrigger,
            value,
        });
    }
    for hz in DISPLAY_HZ {
        for axis in [false, true] {
            let (name, config) = if axis {
                (
                    "Throttle",
                    InputConfig::new()
                        .action("Throttle", ActionKind::Axis1D)
                        .binding(Binding::new(
                            "Throttle",
                            InputSource::gamepad_axis(GamepadAxis::RightTrigger),
                        )),
                )
            } else {
                (
                    "Jump",
                    InputConfig::new()
                        .action("Jump", ActionKind::Button)
                        .binding(Binding::new(
                            "Jump",
                            InputSource::gamepad_button(GamepadButton::South),
                        )),
                )
            };
            let mut app = app_at(config, hz, name);
            app.world_mut().write_message(GamepadConnected {
                device: 1,
                name: "Test Pad".into(),
            });
            app.update();
            let got = if axis {
                run_taps(&mut app, hz, 5, &|app| pad_axis(app, 0.8), &|app| {
                    pad_axis(app, 0.0)
                })
            } else {
                run_taps(&mut app, hz, 5, &|app| pad_button(app, 1.0), &|app| {
                    pad_button(app, 0.0)
                })
            };
            assert_once_per_tap(if axis { "pad axis" } else { "pad button" }, hz, 5, got);
        }
    }
}

/// A chord (`KeyC` while `Shift` is held): each tap of the chorded key is one press.
#[test]
fn chord_taps_are_once_per_tap() {
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Shift", ActionKind::Button)
            .action("Combo", ActionKind::Button)
            .binding(Binding::new("Shift", InputSource::key("ShiftLeft")))
            .binding(
                Binding::new("Combo", InputSource::key("KeyC")).with_trigger(Trigger::Chord("Shift".into())),
            );
        let mut app = app_at(config, hz, "Combo");
        send_key(&mut app, "ShiftLeft", ButtonState::Pressed);
        for _ in 0..frames_per_step(hz) {
            app.update();
        }
        let got = run_taps(
            &mut app,
            hz,
            5,
            &|app| send_key(app, "KeyC", ButtonState::Pressed),
            &|app| send_key(app, "KeyC", ButtonState::Released),
        );
        assert_once_per_tap("chord", hz, 5, got);
    }
}

/// Touch through mouse emulation (the left button a finger holds) and a virtual control's
/// injection: each touch is one press.
#[test]
fn touch_and_injected_presses_are_once_per_touch() {
    fn touch(app: &mut App, phase: TouchPhase) {
        app.world_mut().write_message(TouchInput {
            window: Entity::PLACEHOLDER,
            id: 7,
            phase,
            position: (40.0, 40.0),
            timestamp: regia_platform::InputTimestamp::ZERO,
        });
    }
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Tap", ActionKind::Button)
            .binding(Binding::new("Tap", InputSource::MouseButton(MouseButton::Left)));
        let mut app = app_at(config, hz, "Tap");
        app.insert_resource(TouchMouseEmulation(true));
        let got = run_taps(&mut app, hz, 5, &|app| touch(app, TouchPhase::Started), &|app| {
            touch(app, TouchPhase::Ended)
        });
        assert_once_per_tap("touch emulation", hz, 5, got);

        let config = InputConfig::new().action("Fire", ActionKind::Button);
        let mut app = app_at(config, hz, "Fire");
        let got = run_taps(
            &mut app,
            hz,
            5,
            &|app| {
                app.world_mut()
                    .resource_mut::<InputInjection>()
                    .hold("Fire", regia_core::math::Vec3::X);
            },
            &|app| app.world_mut().resource_mut::<InputInjection>().release("Fire"),
        );
        assert_once_per_tap("held injection", hz, 5, got);
    }
}

/// A `Hold` trigger: the press (`Started`) and the hold firing (`Triggered`) are each reported
/// once, however the display rate splits them over frames.
#[test]
fn hold_reports_start_and_fire_once_each() {
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Charge", ActionKind::Button)
            .binding(Binding::new("Charge", InputSource::key("KeyH")).with_trigger(Trigger::Hold(0.1)));
        let mut app = app_at(config, hz, "Charge");
        send_key(&mut app, "KeyH", ButtonState::Pressed);
        // 0.5 s held: well past the 0.1 s threshold at every rate.
        for _ in 0..(hz / 2.0) as usize {
            app.update();
        }
        send_key(&mut app, "KeyH", ButtonState::Released);
        for _ in 0..frames_per_step(hz) {
            app.update();
        }
        let counts = app.world().resource::<Counts>();
        assert_eq!(
            (counts.frames, counts.steps),
            (2, 2),
            "Hold at {hz} Hz: Started then Triggered, one frame and one step each (frames {:?})",
            counts.frame_numbers
        );
    }
}

/// The per-step guarantee is untouched: a multi-step frame (30 Hz display) still reports the
/// press on its first step only, and a 60 Hz display (one step per frame) reports it on the
/// press frame.
#[test]
fn stepped_frames_still_report_the_press_on_its_own_frame() {
    for hz in [30.0, 60.0] {
        let config = InputConfig::new()
            .action("Jump", ActionKind::Button)
            .binding(Binding::new("Jump", InputSource::key("Space")));
        let mut app = app_at(config, hz, "Jump");
        app.update();
        send_key(&mut app, "Space", ButtonState::Pressed);
        app.update();
        let frame = app.world().resource::<Time>().frame_count();
        let counts = app.world().resource::<Counts>();
        assert_eq!(
            counts.frame_numbers,
            vec![frame],
            "{hz} Hz: the press frame reports it"
        );
        assert_eq!(counts.steps, 1, "{hz} Hz: one step-level press");
    }
}

/// A `Pulse` fires on the press and then on fixed steps: every step-level fire is reported on
/// exactly one frame, the press included (it is previewed on a banked frame at fast rates).
#[test]
fn pulse_ticks_are_reported_once_each() {
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Fire", ActionKind::Button)
            .binding(Binding::new("Fire", InputSource::key("KeyF")).with_trigger(Trigger::Pulse(0.1)));
        let mut app = app_at(config, hz, "Fire");
        app.update();
        send_key(&mut app, "KeyF", ButtonState::Pressed);
        for _ in 0..(hz * 0.55) as usize {
            app.update();
        }
        send_key(&mut app, "KeyF", ButtonState::Released);
        for _ in 0..frames_per_step(hz) {
            app.update();
        }
        let counts = app.world().resource::<Counts>();
        assert!(
            counts.steps >= 5,
            "Pulse(0.1) held 0.55 s at {hz} Hz fires at least five times, got {}",
            counts.steps
        );
        assert_eq!(
            counts.frames, counts.steps,
            "Pulse at {hz} Hz: each step-level fire is one frame-level report (frames {:?})",
            counts.frame_numbers
        );
    }
}

/// A `Hold` held across a pause: wherever the pause falls (including a hold already due when
/// the simulation stops), the press and the fire are each reported once, and nothing is
/// reported while paused.
#[test]
fn a_hold_across_a_pause_fires_once() {
    for hz in [60.0, 144.0, 240.0] {
        for pause_at in 1..16usize {
            let config = InputConfig::new()
                .action("Charge", ActionKind::Button)
                .binding(Binding::new("Charge", InputSource::key("KeyH")).with_trigger(Trigger::Hold(0.1)));
            let mut app = app_at(config, hz, "Charge");
            send_key(&mut app, "KeyH", ButtonState::Pressed);
            let mut paused_reports = 0;
            for frame in 0..(hz / 2.0) as usize + 20 {
                let paused = (pause_at..pause_at + 20).contains(&frame);
                app.world_mut().resource_mut::<Time>().paused = paused;
                app.update();
                if paused
                    && app
                        .world()
                        .resource::<Actions>()
                        .just_pressed_this_frame("Charge")
                {
                    paused_reports += 1;
                }
            }
            send_key(&mut app, "KeyH", ButtonState::Released);
            app.update();
            let counts = app.world().resource::<Counts>();
            assert_eq!(
                (counts.frames, counts.steps, paused_reports),
                (2, 2, 0),
                "Hold at {hz} Hz paused from frame {pause_at}: (frame reports, step fires, reports while \
                 paused) (frames {:?})",
                counts.frame_numbers
            );
        }
    }
}

/// An auto-repeat assist (ADR-2646) repeats on fixed steps only: each step-level repeat is one
/// frame-level report, and the press is not repeated on the banked frames before the first step.
#[test]
fn auto_repeat_is_reported_once_per_repeat() {
    for hz in DISPLAY_HZ {
        let config = InputConfig::new()
            .action("Next", ActionKind::Button)
            .binding(Binding::new("Next", InputSource::key("ArrowDown")));
        let mut app = app_at(config, hz, "Next");
        let mut assists = InputAssists::default();
        assists.set(
            "Next",
            ActionAssist {
                repeat: Some(RepeatRate {
                    delay_secs: 0.1,
                    interval_secs: 0.1,
                }),
                ..Default::default()
            },
        );
        app.insert_resource(assists);
        app.update();
        send_key(&mut app, "ArrowDown", ButtonState::Pressed);
        for _ in 0..(hz * 0.55) as usize {
            app.update();
        }
        send_key(&mut app, "ArrowDown", ButtonState::Released);
        for _ in 0..frames_per_step(hz) {
            app.update();
        }
        let counts = app.world().resource::<Counts>();
        assert!(
            counts.steps >= 5,
            "a 0.1 s repeat held 0.55 s at {hz} Hz fires at least five times, got {}",
            counts.steps
        );
        assert_eq!(
            counts.frames, counts.steps,
            "auto-repeat at {hz} Hz: each step-level fire is one frame-level report (frames {:?})",
            counts.frame_numbers
        );
    }
}
