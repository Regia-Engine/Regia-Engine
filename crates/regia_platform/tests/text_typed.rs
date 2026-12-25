// SPDX-License-Identifier: MPL-2.0
//! `TextTyped` (ADR-14498): the text a key press typed, as the OS layout produced it, beside
//! `KeyboardInput` (whose literal shape stays unchanged).

use regia_app::prelude::*;
use regia_platform::{ButtonState, InputTimingPlugin, KeySynthetic, KeyboardInput, TextTyped};

fn window() -> Entity {
    Entity::PLACEHOLDER
}

#[test]
fn a_key_event_with_text_types_it() {
    let typed = TextTyped::from_key(window(), Some("é"), ButtonState::Pressed, false);
    assert_eq!(
        typed,
        Some(TextTyped {
            window: window(),
            text: "é".to_string()
        })
    );
    // Several characters (a dead-key fallback) stay together.
    assert_eq!(
        TextTyped::from_key(window(), Some("^e"), ButtonState::Pressed, false).map(|t| t.text),
        Some("^e".to_string())
    );
}

#[test]
fn releases_synthetic_presses_and_control_text_type_nothing() {
    assert_eq!(
        TextTyped::from_key(window(), Some("é"), ButtonState::Released, false),
        None
    );
    assert_eq!(
        TextTyped::from_key(window(), Some("é"), ButtonState::Pressed, true),
        None
    );
    assert_eq!(
        TextTyped::from_key(window(), None, ButtonState::Pressed, false),
        None
    );
    // Enter, Backspace, Tab, Escape: read the key, not text.
    for control in ["\r", "\n", "\u{8}", "\t", "\u{1b}", "\u{7f}"] {
        assert_eq!(
            TextTyped::from_key(window(), Some(control), ButtonState::Pressed, false),
            None,
            "{control:?}"
        );
    }
    assert_eq!(
        TextTyped::from_key(window(), Some("a\u{8}"), ButtonState::Pressed, false).map(|t| t.text),
        Some("a".to_string())
    );
}

#[test]
fn the_input_messages_are_registered_for_headless_apps() {
    let mut app = App::new();
    app.add_plugins(InputTimingPlugin);
    let input = app.world_mut().write_message(KeyboardInput {
        window: window(),
        physical_key: "Digit2".into(),
        logical_key: "é".into(),
        state: ButtonState::Pressed,
        repeat: false,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
    let Some(input) = input else {
        panic!("KeyboardInput not registered");
    };
    assert!(
        app.world_mut()
            .write_message(KeySynthetic {
                window: window(),
                input
            })
            .is_some()
    );
    assert!(
        app.world_mut()
            .write_message(TextTyped {
                window: window(),
                text: "é".into()
            })
            .is_some()
    );
    let typed: Vec<String> = app
        .world_mut()
        .resource_mut::<Messages<TextTyped>>()
        .drain()
        .map(|t| t.text)
        .collect();
    assert_eq!(typed, ["é"]);
}
