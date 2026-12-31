// SPDX-License-Identifier: MPL-2.0
//! Spec 140 § 6.2 (IOS-13, Linux half; ADR-10925): text from the iOS on-screen keyboard reaches a
//! focused text field. winit's UIKit text view turns an uncomposed `insertText:` into one `KeyboardInput` per
//! character (`logical_key` = the character, physical key unidentified) and `deleteBackward` into
//! `Backspace`; the runner names the keyboard's Return `Enter`. These are exactly the messages
//! written here. Focus on the field turns the primary window's `ime_enabled` on, which is the
//! request that shows the keyboard (`set_ime_allowed` → `becomeFirstResponder`).
//! Headless: no window, no GPU, fixed steps.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_platform::{ButtonState, PrimaryWindow, Window};
use regia_ui::focus::FocusState;
use regia_ui::prelude::*;
use regia_ui::text_input::TextInput;

fn app() -> App {
    let mut app = App::new();
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    app
}

/// One `insertText:` character or a named key, pressed then released, as winit's iOS view sends it.
fn soft_key(app: &mut App, logical: &str) {
    for state in [ButtonState::Pressed, ButtonState::Released] {
        app.world_mut().write_message(regia_platform::KeyboardInput {
            window: Entity::PLACEHOLDER,
            // winit reports `PhysicalKey::Unidentified` for soft-keyboard text.
            physical_key: "Unidentified".into(),
            logical_key: logical.into(),
            state,
            repeat: false,
            timestamp: Default::default(),
        });
        app.update();
    }
}

/// `insertText:` of a whole string: winit splits it into characters.
fn insert_text(app: &mut App, text: &str) {
    for c in text.chars() {
        soft_key(app, &c.to_string());
    }
}

fn field_text(app: &App, field: Entity) -> String {
    app.world().get::<TextInput>(field).expect("field").text.clone()
}

#[test]
fn soft_keyboard_text_reaches_the_focused_field() {
    let mut app = app();
    let window = app.world_mut().spawn((Window::default(), PrimaryWindow)).id();
    let root = app
        .world_mut()
        .spawn((
            UiRoot::default(),
            NodeStyle::new(Style {
                size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                ..Default::default()
            }),
        ))
        .id();
    let field = app
        .world_mut()
        .spawn((
            UiNode,
            NodeStyle::new(Style {
                size: [Dimension::Points(240.0), Dimension::Points(44.0)],
                ..Default::default()
            }),
            TextInput::default(),
        ))
        .id();
    app.world_mut().entity_mut(root).add_child(field);
    for _ in 0..6 {
        app.update();
    }
    // A tap on the field focuses it (the pointer path); set the focus the same way directly.
    app.world_mut().resource_mut::<FocusState>().focused = Some(field);
    app.update();
    assert_eq!(app.world().resource::<FocusState>().focused, Some(field));
    assert!(
        app.world().get::<Window>(window).expect("window").ime_enabled,
        "a focused text field asks for the on-screen keyboard"
    );

    // Predictive text inserts a word and a space; accents, an emoji joined with ZWJ, a deletion.
    insert_text(&mut app, "héllo ");
    assert_eq!(field_text(&app, field), "héllo ");
    insert_text(&mut app, "👩\u{200d}💻");
    assert_eq!(field_text(&app, field), "héllo 👩\u{200d}💻");
    soft_key(&mut app, "Backspace");
    assert_eq!(field_text(&app, field), "héllo ", "one grapheme deleted");

    // A word that is also a key name arrives one character at a time, so it is typed as text.
    insert_text(&mut app, "left");
    assert_eq!(field_text(&app, field), "héllo left");

    // The keyboard's Return (`\n`, named `Enter` by the runner) submits a single-line field.
    soft_key(&mut app, "Enter");
    let submitted: Vec<String> = app
        .world_mut()
        .resource_mut::<Messages<UiEvent>>()
        .drain()
        .filter_map(|e| match e.kind {
            UiEventKind::Submitted(text) => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(submitted, ["héllo left"]);

    // The field goes away: no text focus, so the keyboard request goes away.
    app.world_mut().entity_mut(field).despawn();
    for _ in 0..2 {
        app.update();
    }
    assert!(!app.world().get::<Window>(window).expect("window").ime_enabled);
}
