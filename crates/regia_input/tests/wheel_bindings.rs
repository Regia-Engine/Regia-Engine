// SPDX-License-Identifier: MPL-2.0
//! Mouse-wheel input sources (ADR-16514): each whole wheel notch is one press of a button action
//! bound to [`InputSource::MouseWheel`], at every display rate against the 60 Hz fixed loop, and
//! [`InputSource::MouseWheelAxis`] reads the wheel's motion as an analog value.
//!
//! Every test drives deterministic frame durations (`TimeUpdateStrategy::ManualDuration`) and
//! counts presses two ways: frames on which `just_pressed_this_frame` is true (read in `Update`)
//! and fixed steps on which the step-level `just_pressed` is true (read in `FixedUpdate`).

use std::time::Duration;

use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_input::{PointerClaims, RebindMode, binding_label, source_label, start_rebind};
use regia_platform::{MouseWheel, WheelUnit};

/// The display rates the multi-notch scenarios run at, against the 60 Hz fixed loop.
const DISPLAY_HZ: [f64; 5] = [30.0, 60.0, 144.0, 240.0, 430.0];

/// Press counts for every watched action.
#[derive(Resource, Default)]
struct Counts {
    /// The watched actions.
    actions: Vec<String>,
    /// Frames on which `just_pressed_this_frame` was true, per action (`Update`).
    frames: Vec<u32>,
    /// Fixed steps on which the step-level `just_pressed` was true, per action (`FixedUpdate`).
    steps: Vec<u32>,
    /// The last `axis1d` value read in `Update`, per action.
    axis: Vec<f32>,
}

fn frame_reader(actions: Res<Actions>, mut counts: ResMut<Counts>) {
    for i in 0..counts.actions.len() {
        if actions.just_pressed_this_frame(&counts.actions[i]) {
            counts.frames[i] += 1;
        }
        counts.axis[i] = actions.axis1d(&counts.actions[i]);
    }
}

fn step_reader(actions: Res<Actions>, mut counts: ResMut<Counts>) {
    for i in 0..counts.actions.len() {
        if actions.just_pressed(&counts.actions[i]) {
            counts.steps[i] += 1;
        }
    }
}

/// Shooter-style bindings: weapon cycling on the vertical wheel's two directions, and a zoom
/// on the wheel axis.
fn config() -> InputConfig {
    InputConfig::new()
        .action("NextWeapon", ActionKind::Button)
        .action("PreviousWeapon", ActionKind::Button)
        .action("Zoom", ActionKind::Axis1D)
        .action("Jump", ActionKind::Button)
        .binding(Binding::new("NextWeapon", InputSource::wheel_up()))
        .binding(Binding::new("PreviousWeapon", InputSource::wheel_down()))
        .binding(Binding::new("Zoom", InputSource::mouse_wheel_axis(WheelAxis::Y)))
        .binding(Binding::new("Jump", InputSource::key("Space")))
}

/// A headless input app: a 60 Hz fixed loop, frames of `1 / display_hz` seconds, and the counting
/// readers on `actions`.
fn app_at(display_hz: f64, actions: &[&str]) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / display_hz,
    )));
    let mut fixed = FixedTime::default();
    fixed.hz = 60.0;
    app.insert_resource(fixed);
    app.add_plugins(InputPlugin::new(config()));
    app.insert_resource(Counts {
        actions: actions.iter().map(|a| (*a).to_string()).collect(),
        frames: vec![0; actions.len()],
        steps: vec![0; actions.len()],
        axis: vec![0.0; actions.len()],
    });
    app.add_systems(Update, frame_reader);
    app.add_systems(FixedUpdate, step_reader.after(InputSet::Evaluation));
    app
}

fn wheel(app: &mut App, x: f32, y: f32, unit: WheelUnit) {
    app.world_mut().write_message(MouseWheel {
        window: Entity::PLACEHOLDER,
        delta: (x, y),
        unit,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

fn run(app: &mut App, frames: usize) {
    for _ in 0..frames {
        app.update();
    }
}

fn counts(app: &App) -> (&[u32], &[u32]) {
    let counts = app.world().resource::<Counts>();
    (&counts.frames, &counts.steps)
}

/// One wheel notch up is one press of the action bound to the wheel-up source, and nothing else.
#[test]
fn one_wheel_notch_up_is_one_press_of_the_wheel_up_binding() {
    let mut app = app_at(60.0, &["NextWeapon", "PreviousWeapon"]);
    run(&mut app, 3);
    wheel(&mut app, 0.0, 1.0, WheelUnit::Line);
    run(&mut app, 20);
    let (frames, steps) = counts(&app);
    assert_eq!(
        steps,
        [1, 0],
        "one notch up: one step-level press of NextWeapon only"
    );
    assert_eq!(
        frames,
        [1, 0],
        "one notch up: one frame-level press of NextWeapon only"
    );
}

/// One notch down presses the wheel-down binding only.
#[test]
fn one_wheel_notch_down_presses_only_the_wheel_down_binding() {
    let mut app = app_at(60.0, &["NextWeapon", "PreviousWeapon"]);
    run(&mut app, 3);
    wheel(&mut app, 0.0, -1.0, WheelUnit::Line);
    run(&mut app, 20);
    let (frames, steps) = counts(&app);
    assert_eq!(steps, [0, 1]);
    assert_eq!(frames, [0, 1]);
}

/// Three notches in one event are three presses, seen by the simulation and by frame-level
/// readers, at every display rate.
#[test]
fn n_notches_in_one_event_are_n_presses_at_every_display_rate() {
    for hz in DISPLAY_HZ {
        let mut app = app_at(hz, &["NextWeapon"]);
        run(&mut app, 3);
        wheel(&mut app, 0.0, 3.0, WheelUnit::Line);
        run(&mut app, 120);
        let (frames, steps) = counts(&app);
        assert_eq!(
            steps,
            [3],
            "{hz} Hz display: 3 notches must be 3 step-level presses"
        );
        assert_eq!(
            frames,
            [3],
            "{hz} Hz display: 3 notches must be 3 frame-level presses"
        );
    }
}

/// One notch on each of several consecutive frames (a fast spin on a high-rate display, where most
/// frames run no fixed step) still gives one press per notch.
#[test]
fn a_notch_on_each_of_several_frames_is_one_press_each() {
    for hz in DISPLAY_HZ {
        let mut app = app_at(hz, &["NextWeapon"]);
        run(&mut app, 3);
        for _ in 0..4 {
            wheel(&mut app, 0.0, 1.0, WheelUnit::Line);
            app.update();
        }
        run(&mut app, 120);
        let (frames, steps) = counts(&app);
        assert_eq!(
            steps,
            [4],
            "{hz} Hz display: 4 notches must be 4 step-level presses"
        );
        assert_eq!(
            frames,
            [4],
            "{hz} Hz display: 4 notches must be 4 frame-level presses"
        );
    }
}

/// A touchpad's pixel deltas add up: four 10 px events are one 40 px line, one notch.
#[test]
fn pixel_deltas_carry_until_they_make_a_whole_notch() {
    let mut app = app_at(60.0, &["NextWeapon"]);
    run(&mut app, 3);
    for _ in 0..3 {
        wheel(&mut app, 0.0, 10.0, WheelUnit::Pixel);
        app.update();
    }
    run(&mut app, 10);
    assert_eq!(counts(&app).1, [0], "three quarters of a notch is no press");
    wheel(&mut app, 0.0, 10.0, WheelUnit::Pixel);
    run(&mut app, 10);
    assert_eq!(counts(&app).1, [1], "the fourth quarter completes the notch");
}

/// A turn back the other way drops the carried fraction: half a notch up then half down is not a
/// press either way.
#[test]
fn a_reversed_turn_drops_the_carried_fraction() {
    let mut app = app_at(60.0, &["NextWeapon", "PreviousWeapon"]);
    run(&mut app, 3);
    wheel(&mut app, 0.0, 0.5, WheelUnit::Line);
    app.update();
    wheel(&mut app, 0.0, -0.5, WheelUnit::Line);
    app.update();
    wheel(&mut app, 0.0, 0.5, WheelUnit::Line);
    run(&mut app, 10);
    assert_eq!(counts(&app).1, [0, 0]);
}

/// A flung free-spinning wheel queues at most [`regia_input::MAX_PENDING_WHEEL_NOTCHES`] presses.
#[test]
fn a_flung_wheel_queues_at_most_the_cap() {
    let mut app = app_at(60.0, &["NextWeapon"]);
    run(&mut app, 3);
    wheel(&mut app, 0.0, 500.0, WheelUnit::Line);
    run(&mut app, 400);
    assert_eq!(counts(&app).1, [regia_input::MAX_PENDING_WHEEL_NOTCHES]);
}

/// The wheel axis reads the frame's wheel motion, in lines, for one frame.
#[test]
fn the_wheel_axis_reads_lines_for_an_axis1d_action() {
    let mut app = app_at(60.0, &["Zoom"]);
    run(&mut app, 3);
    wheel(&mut app, 0.0, 2.0, WheelUnit::Line);
    app.update();
    assert_eq!(app.world().resource::<Counts>().axis, [2.0], "two lines up");
    app.update();
    assert_eq!(app.world().resource::<Counts>().axis, [0.0], "the wheel stopped");
    wheel(&mut app, 0.0, -80.0, WheelUnit::Pixel);
    app.update();
    assert_eq!(
        app.world().resource::<Counts>().axis,
        [-2.0],
        "80 px down is two lines down"
    );
}

/// The wheel's axis reaches the frame-level reader on a multi-step frame (30 Hz display: two
/// steps per frame) once, not once per step.
#[test]
fn the_wheel_axis_is_applied_once_on_a_multi_step_frame() {
    let mut app = app_at(30.0, &["Zoom"]);
    run(&mut app, 3);
    wheel(&mut app, 0.0, 1.0, WheelUnit::Line);
    app.update();
    assert_eq!(app.world().resource::<Counts>().axis, [1.0]);
}

/// Marks every frame the wheel moves as the UI's, as `regia_ui` does while the pointer is over a
/// scroll list.
fn claim_the_wheel(mouse: Res<Mouse>, mut claims: ResMut<PointerClaims>) {
    let moved = mouse.wheel() != regia_core::math::Vec2::ZERO;
    claims.set_wheel_claimed(moved);
}

/// A notch the UI took (a list scrolled under the pointer) presses nothing, then or later.
#[test]
fn a_ui_claimed_notch_presses_nothing() {
    for hz in DISPLAY_HZ {
        let mut app = app_at(hz, &["NextWeapon"]);
        app.add_systems(
            PreUpdate,
            claim_the_wheel
                .after(InputSet::Devices)
                .before(InputSet::Evaluation),
        );
        run(&mut app, 3);
        wheel(&mut app, 0.0, 2.0, WheelUnit::Line);
        run(&mut app, 60);
        let (frames, steps) = counts(&app);
        assert_eq!(steps, [0], "{hz} Hz display");
        assert_eq!(frames, [0], "{hz} Hz display");
        assert_eq!(app.world().resource::<Counts>().axis, [0.0]);
    }
}

/// Scrolling during a rebind capture binds the wheel: a button action gets the notch direction
/// ("Mouse Wheel Up"), an analog action gets the wheel axis.
#[test]
fn scrolling_during_a_rebind_capture_binds_the_wheel() {
    let mut app = app_at(60.0, &["Jump"]);
    run(&mut app, 3);
    start_rebind(app.world_mut(), "Gameplay", "Jump", RebindMode::Single).expect("start");
    app.update();
    wheel(&mut app, 0.0, 1.0, WheelUnit::Line);
    run(&mut app, 2);
    let config = app.world().resource::<InputConfig>();
    assert_eq!(
        binding_label(config, "Gameplay", "Jump").as_deref(),
        Some("Mouse Wheel Up")
    );

    start_rebind(app.world_mut(), "Gameplay", "Zoom", RebindMode::Single).expect("start");
    app.update();
    wheel(&mut app, 0.0, -1.0, WheelUnit::Line);
    run(&mut app, 2);
    let config = app.world().resource::<InputConfig>();
    assert_eq!(
        binding_label(config, "Gameplay", "Zoom").as_deref(),
        Some("Mouse Wheel")
    );
}

/// The wheel sources' labels, as rebinding menus show them.
#[test]
fn wheel_sources_have_readable_labels() {
    assert_eq!(source_label(&InputSource::wheel_up()), "Mouse Wheel Up");
    assert_eq!(source_label(&InputSource::wheel_down()), "Mouse Wheel Down");
    assert_eq!(
        source_label(&InputSource::mouse_wheel(WheelAxis::X, WheelDirection::Negative)),
        "Mouse Wheel X-"
    );
    assert_eq!(
        source_label(&InputSource::mouse_wheel_axis(WheelAxis::Y)),
        "Mouse Wheel"
    );
}

/// The wheel sources round-trip through RON, the shape of `config/input.ron` and of the player's
/// `input_overrides.ron`.
#[test]
fn wheel_sources_round_trip_through_ron() {
    for source in [
        InputSource::wheel_up(),
        InputSource::wheel_down(),
        InputSource::mouse_wheel(WheelAxis::X, WheelDirection::Positive),
        InputSource::mouse_wheel_axis(WheelAxis::X),
    ] {
        let text = ron::to_string(&source).expect("serialize");
        let back: InputSource = ron::from_str(&text).expect("parse");
        assert_eq!(back, source, "{text}");
    }
}
