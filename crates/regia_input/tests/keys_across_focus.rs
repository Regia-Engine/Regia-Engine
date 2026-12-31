// SPDX-License-Identifier: MPL-2.0
//! Keys held across a focus gain (ADR-14498).
//!
//! When a window gains focus with a key already down, the platform reports that key pressed and
//! marks the event synthetic (`regia_platform::KeySynthetic`). Such a press must not fire
//! `just_pressed` (a one-shot action would trigger from a key pressed in another window) and must
//! not make the key pressed; only a release and a new press inside the window do.
//!
//! Frames advance by a fixed 1/60 s so the action edges are one fixed step, independent of the
//! wall clock.

use std::time::Duration;

use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_platform::{ButtonState, InputTimestamp, KeySynthetic, KeyboardInput, WindowFocused};

fn app() -> App {
    let config = InputConfig::new()
        .action("Jump", ActionKind::Button)
        .binding(Binding::new("Jump", InputSource::key("Space")));
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.add_plugins(InputPlugin::without_devices(config));
    app.update();
    app
}

fn key(app: &mut App, state: ButtonState, repeat: bool, synthetic: bool) {
    let input = app
        .world_mut()
        .write_message(KeyboardInput {
            window: Entity::PLACEHOLDER,
            physical_key: "Space".into(),
            logical_key: " ".into(),
            state,
            repeat,
            timestamp: InputTimestamp::ZERO,
        })
        .expect("KeyboardInput is registered by InputPlugin");
    if synthetic {
        app.world_mut().write_message(KeySynthetic {
            window: Entity::PLACEHOLDER,
            input,
        });
    }
}

fn focus(app: &mut App, focused: bool) {
    app.world_mut().write_message(WindowFocused {
        window: Entity::PLACEHOLDER,
        focused,
    });
}

/// (keyboard just_pressed, keyboard pressed, action just_pressed, action pressed, held before focus)
fn state(app: &App) -> (bool, bool, bool, bool, bool) {
    let keyboard = app.world().resource::<Keyboard>();
    let actions = app.world().resource::<Actions>();
    (
        keyboard.just_pressed("Space"),
        keyboard.pressed("Space"),
        actions.just_pressed("Jump"),
        actions.pressed("Jump"),
        keyboard.held_before_focus("Space"),
    )
}

#[test]
fn a_key_held_across_focus_gain_gives_no_press_until_pressed_again() {
    let mut app = app();

    // The window gains focus with Space already down: the platform reports a synthetic press.
    focus(&mut app, true);
    key(&mut app, ButtonState::Pressed, false, true);
    app.update();
    assert_eq!(
        state(&app),
        (false, false, false, false, true),
        "synthetic press on focus gain"
    );

    // Auto-repeat of the same held key: still no press.
    key(&mut app, ButtonState::Pressed, true, false);
    app.update();
    assert_eq!(
        state(&app),
        (false, false, false, false, true),
        "auto-repeat of the held key"
    );

    // Released: silent (it was never pressed here).
    key(&mut app, ButtonState::Released, false, false);
    app.update();
    assert!(!app.world().resource::<Keyboard>().just_released("Space"));
    assert_eq!(
        state(&app),
        (false, false, false, false, false),
        "release of the held key"
    );

    // Pressed again inside the window: an ordinary press.
    key(&mut app, ButtonState::Pressed, false, false);
    app.update();
    assert_eq!(
        state(&app),
        (true, true, true, true, false),
        "a new press inside the window"
    );
    key(&mut app, ButtonState::Released, false, false);
    app.update();
    assert!(app.world().resource::<Keyboard>().just_released("Space"));
}

#[test]
fn a_synthetic_release_releases_a_key_this_app_pressed() {
    let mut app = app();
    key(&mut app, ButtonState::Pressed, false, false);
    app.update();
    assert!(app.world().resource::<Keyboard>().pressed("Space"));

    // The platform reports a synthetic release and no focus-loss message. A key this app
    // pressed is just-released. A focus-loss message would release it by a different path.
    key(&mut app, ButtonState::Released, false, true);
    app.update();
    let keyboard = app.world().resource::<Keyboard>();
    assert!(!keyboard.pressed("Space"));
    assert!(keyboard.just_released("Space"));
    assert!(!keyboard.held_before_focus("Space"));
}

#[test]
fn focus_loss_forgets_a_key_held_since_before_focus() {
    let mut app = app();
    focus(&mut app, true);
    key(&mut app, ButtonState::Pressed, false, true);
    app.update();
    assert!(app.world().resource::<Keyboard>().held_before_focus("Space"));

    focus(&mut app, false);
    app.update();
    let keyboard = app.world().resource::<Keyboard>();
    assert!(!keyboard.held_before_focus("Space"));
    assert!(
        !keyboard.just_released("Space"),
        "a key never pressed here is not released"
    );
}

#[test]
fn an_unmarked_press_is_an_ordinary_press() {
    let mut app = app();
    focus(&mut app, true);
    key(&mut app, ButtonState::Pressed, false, false);
    app.update();
    assert_eq!(state(&app), (true, true, true, true, false));
}
