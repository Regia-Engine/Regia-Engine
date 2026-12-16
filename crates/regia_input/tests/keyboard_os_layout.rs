// SPDX-License-Identifier: MPL-2.0
//! The keyboard's OS layout lookup (ADR-14602): physical aliases of a logical key, prompt labels
//! of physical keys, and the layout generation, against a fixed French AZERTY keymap.

use regia_app::prelude::*;
use regia_input::{InputPlugin, KeyCode, Keyboard, KeyboardLayout, KeyboardLayoutChanged, KeymapSource};
use regia_platform::{ButtonState, InputTimestamp, KeyboardInput, KeymapEntry, OsKeymap};

/// The unmodified French AZERTY keys that differ from US QWERTY, plus a Caps Lock remapped to
/// Backspace.
fn azerty() -> OsKeymap {
    OsKeymap::new(
        Some("French".into()),
        vec![
            KeymapEntry::new("KeyQ", "a"),
            KeymapEntry::new("KeyW", "z"),
            KeymapEntry::new("KeyA", "q"),
            KeymapEntry::new("KeyZ", "w"),
            KeymapEntry::new("Semicolon", "m"),
            KeymapEntry::new("KeyM", ","),
            KeymapEntry::new("Digit1", "&"),
            KeymapEntry::new("BracketLeft", "Dead(Some('^'))"),
            KeymapEntry::new("Backspace", "Backspace"),
            KeymapEntry::new("CapsLock", "Backspace"),
            KeymapEntry::new("ShiftLeft", "Shift"),
        ],
    )
}

fn keyboard() -> Keyboard {
    let mut keyboard = Keyboard::default();
    keyboard.set_keymap(azerty());
    keyboard
}

#[test]
fn azerty_a_is_on_the_physical_q_key() {
    let keyboard = keyboard();
    assert_eq!(keyboard.physical_keys("a"), vec![KeyCode::new("KeyQ")]);
    assert_eq!(keyboard.physical_keys("A"), vec![KeyCode::new("KeyQ")]);
    assert_eq!(keyboard.physical_keys("q"), vec![KeyCode::new("KeyA")]);
}

#[test]
fn azerty_q_key_is_labelled_a() {
    let keyboard = keyboard();
    assert_eq!(keyboard.label_of(&KeyCode::new("KeyQ")).as_deref(), Some("a"));
    assert_eq!(keyboard.label_of(&KeyCode::new("Digit1")).as_deref(), Some("&"));
    assert_eq!(
        keyboard.label_of(&KeyCode::new("BracketLeft")).as_deref(),
        Some("^")
    );
    assert_eq!(
        keyboard.logical_key(&KeyCode::new("BracketLeft")),
        Some("Dead(Some('^'))")
    );
    assert_eq!(keyboard.layout_name(), Some("French"));
    assert_eq!(keyboard.layout_source(), KeymapSource::Os);
}

#[test]
fn every_alias_is_returned() {
    let keyboard = keyboard();
    assert_eq!(
        keyboard.physical_keys("Backspace"),
        vec![KeyCode::new("Backspace"), KeyCode::new("CapsLock")]
    );
    assert!(keyboard.physical_keys("ß").is_empty());
}

#[test]
fn changing_the_keymap_bumps_the_generation() {
    let mut keyboard = Keyboard::default();
    let start = keyboard.layout_generation();
    keyboard.set_keymap(azerty());
    let after_azerty = keyboard.layout_generation();
    assert!(after_azerty > start);
    keyboard.set_keymap(azerty());
    assert_eq!(
        keyboard.layout_generation(),
        after_azerty,
        "an identical keymap is not a change"
    );
    let qwerty = OsKeymap::new(Some("English (US)".into()), vec![KeymapEntry::new("KeyQ", "q")]);
    keyboard.set_keymap(qwerty);
    assert!(keyboard.layout_generation() > after_azerty);
    assert_eq!(keyboard.physical_keys("a"), Vec::<KeyCode>::new());
}

#[test]
fn presets_answer_without_an_os_keymap() {
    let mut keyboard = Keyboard::default();
    assert_eq!(keyboard.layout_source(), KeymapSource::Preset);
    assert_eq!(keyboard.physical_keys("a"), vec![KeyCode::new("KeyA")]);
    let start = keyboard.layout_generation();
    keyboard.set_preset(KeyboardLayout::Azerty);
    assert!(keyboard.layout_generation() > start);
    assert_eq!(keyboard.physical_keys("a"), vec![KeyCode::new("KeyQ")]);
    assert_eq!(keyboard.label_of(&KeyCode::new("KeyQ")).as_deref(), Some("a"));
    assert_eq!(keyboard.layout_name(), Some("azerty"));
    keyboard.set_keymap(azerty());
    keyboard.clear_keymap();
    assert_eq!(keyboard.layout_source(), KeymapSource::Preset);
}

#[test]
fn preset_physical_keys_returns_every_alias() {
    assert_eq!(
        KeyboardLayout::Azerty.physical_keys("a"),
        vec![KeyCode::new("KeyQ")]
    );
    assert_eq!(
        KeyboardLayout::ColemakDh.physical_keys("z"),
        vec![KeyCode::new("KeyB"), KeyCode::new("IntlBackslash")]
    );
    assert!(KeyboardLayout::Qwerty.physical_keys("é").is_empty());
}

fn press(app: &mut App, physical: &str, logical: &str) {
    let window = Entity::PLACEHOLDER;
    for state in [ButtonState::Pressed, ButtonState::Released] {
        app.world_mut().write_message(KeyboardInput {
            window,
            physical_key: physical.into(),
            logical_key: logical.into(),
            state,
            repeat: false,
            timestamp: InputTimestamp::ZERO,
        });
        app.update();
    }
}

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(InputPlugin::default().without_os_keymap());
    app.update();
    app.world_mut().resource_mut::<Keyboard>().set_keymap(azerty());
    app.update();
    app
}

#[test]
fn an_unmodified_key_press_teaches_a_changed_layout_and_notifies() {
    let mut app = app();
    let start = app.world().resource::<Keyboard>().layout_generation();
    // The OS switched the window to QWERTY: the physical Q key now types q.
    press(&mut app, "KeyQ", "q");
    let keyboard = app.world().resource::<Keyboard>();
    assert_eq!(
        keyboard.physical_keys("q"),
        vec![KeyCode::new("KeyQ"), KeyCode::new("KeyA")]
    );
    assert!(keyboard.layout_generation() > start);
    let changed: Vec<_> = app
        .world_mut()
        .resource_mut::<Messages<KeyboardLayoutChanged>>()
        .drain()
        .collect();
    assert_eq!(
        changed.last().map(|change| change.generation),
        Some(keyboard_generation(&app))
    );
}

fn keyboard_generation(app: &App) -> u64 {
    app.world().resource::<Keyboard>().layout_generation()
}

#[test]
fn shifted_and_caps_locked_presses_teach_nothing() {
    let mut app = app();
    let start = keyboard_generation(&app);
    // Caps Lock on: the same key, upper case.
    press(&mut app, "KeyQ", "A");
    assert_eq!(keyboard_generation(&app), start);
    // Shift held: the digit row types digits on AZERTY.
    app.world_mut().write_message(KeyboardInput {
        window: Entity::PLACEHOLDER,
        physical_key: "ShiftLeft".into(),
        logical_key: "Shift".into(),
        state: ButtonState::Pressed,
        repeat: false,
        timestamp: InputTimestamp::ZERO,
    });
    app.update();
    press(&mut app, "Digit1", "1");
    assert_eq!(keyboard_generation(&app), start);
    assert_eq!(
        app.world()
            .resource::<Keyboard>()
            .label_of(&KeyCode::new("Digit1"))
            .as_deref(),
        Some("&")
    );
}
