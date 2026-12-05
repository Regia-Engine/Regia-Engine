// SPDX-License-Identifier: MPL-2.0
//! Follow-ups of the runtime UI and input wiring (ADR-9450): the
//! pointer gate hides a click on a button the cursor reached in the same frame, `.ui.ron` names a
//! script field (`source: "script:Hud.score"`), and a finger that lands on the UI is the UI's (its taps,
//! swipes and long presses are not gameplay gestures). Headless: no window, no GPU, fixed steps, no
//! goldens.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_platform::{ButtonState, MouseButton, TouchPhase};
use regia_ui::binding::BindSource;
use regia_ui::prelude::*;
use regia_ui::{UiMigrators, parse_ui_ron};

fn ui_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_millis(16)));
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::CursorMoved>()
        .add_message::<regia_platform::MouseButtonInput>()
        .add_message::<regia_platform::TouchInput>()
        .add_message::<regia_platform::MouseWheel>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app
}

fn computed(rect: [f32; 4]) -> ComputedNode {
    ComputedNode {
        rect,
        clip_rect: rect,
        scale: 1.0,
        ..Default::default()
    }
}

fn fire_app() -> (App, Entity) {
    let mut app = ui_app();
    app.add_plugins(InputPlugin::new(
        InputConfig::new()
            .action("Fire", ActionKind::Button)
            .binding(Binding::new("Fire", InputSource::mouse_button(MouseButton::Left))),
    ));
    let button = app
        .world_mut()
        .spawn((Interactable::default(), computed([0.0, 0.0, 100.0, 40.0])))
        .id();
    app.update();
    (app, button)
}

fn write_move(app: &mut App, x: f64, y: f64) {
    app.world_mut().write_message(regia_platform::CursorMoved {
        window: Entity::PLACEHOLDER,
        position: (x, y),
        timestamp: Default::default(),
    });
}

fn write_mouse(app: &mut App, state: ButtonState) {
    app.world_mut().write_message(regia_platform::MouseButtonInput {
        window: Entity::PLACEHOLDER,
        button: MouseButton::Left,
        state,
        timestamp: Default::default(),
    });
}

fn fire_seen(app: &App) -> bool {
    let actions = app.world().resource::<Actions>();
    actions.pressed("Fire") || actions.just_pressed_this_frame("Fire")
}

/// Every message of type `M` since the last call (both buffers, so nothing written earlier in the frame
/// is missed).
fn drain<M: Message + Clone>(app: &App, cursor: &mut regia_ecs::ecs::message::MessageCursor<M>) -> Vec<M> {
    let messages = app.world().resource::<Messages<M>>();
    cursor.read(messages).cloned().collect()
}

/// Item 1 (spec 18 § 4 input routing): the cursor arrives on a button and the button goes down in the
/// same frame. The gameplay "Fire" action must not see that press in any frame, while the UI still
/// takes it (the release clicks the button). The reverse holds too: a press off the button in the frame
/// the cursor leaves it fires in that same frame.
#[test]
fn a_press_in_the_frame_the_cursor_reaches_a_button_does_not_fire() {
    let (mut app, button) = fire_app();
    let mut ui_cursor = app.world().resource::<Messages<UiEvent>>().get_cursor();

    write_move(&mut app, 50.0, 20.0);
    write_mouse(&mut app, ButtonState::Pressed);
    app.update();
    let mut fired = fire_seen(&app);
    app.update();
    fired |= fire_seen(&app);
    assert!(
        !fired,
        "a press in the frame the cursor reached the button must not also fire"
    );
    write_mouse(&mut app, ButtonState::Released);
    app.update();
    assert!(!fire_seen(&app), "the release is the UI's too");
    let clicks: Vec<Entity> = drain(&app, &mut ui_cursor)
        .into_iter()
        .filter(|e| e.kind == UiEventKind::Click)
        .map(|e| e.target)
        .collect();
    assert_eq!(clicks, vec![button], "the UI still takes the click");

    // Leave the button and press in the same frame: gameplay sees it in this very frame.
    write_move(&mut app, 400.0, 300.0);
    write_mouse(&mut app, ButtonState::Pressed);
    app.update();
    assert!(
        fire_seen(&app),
        "a press off the button in the frame the cursor left it fires at once"
    );
    write_mouse(&mut app, ButtonState::Released);
    app.update();
}

/// Item 2 (spec 18 § 5): `.ui.ron` names a script field with the `script:` prefix of a bind source, so
/// a document binds a label to `Hud.score` of the nearest `Hud` script.
#[test]
fn a_ui_ron_script_source_is_a_script_field_binding() {
    let file = parse_ui_ron(
        r#"(version: 10, root: (name: "Score", text: (spans: [""]),
            bind: (source: "script:Hud.score", format: "Score: {:03}")))"#,
        "hud.ui.ron",
        &UiMigrators::default(),
    )
    .expect("the document parses");
    let bind = file.root.bind.as_ref().expect("a bind").to_bind();
    assert_eq!(
        bind.source,
        BindSource::ScriptField("Hud.score".to_owned()),
        "the prefix selects the script-field source"
    );
    assert_eq!(bind.path(), "Hud.score", "the prefix is not part of the path");
    // Plain sources keep their meaning.
    let plain = parse_ui_ron(
        r#"(version: 10, root: (text: (spans: [""]), bind: (source: "Score.value")))"#,
        "plain.ui.ron",
        &UiMigrators::default(),
    )
    .expect("parses");
    assert_eq!(
        plain.root.bind.as_ref().expect("a bind").to_bind().source,
        BindSource::Resource("Score.value".to_owned())
    );
}

fn write_touch(app: &mut App, id: u64, phase: TouchPhase, x: f64, y: f64) {
    app.world_mut().write_message(regia_platform::TouchInput {
        window: Entity::PLACEHOLDER,
        id,
        phase,
        position: (x, y),
        timestamp: Default::default(),
    });
}

fn taps(events: &[GestureEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, GestureEvent::Tap { .. }))
        .count()
}

/// Item 3 (spec 18 § 4, spec 11 § 6): a tap on a button clicks the button and is not a gameplay tap
/// gesture; the same tap off the button is.
#[test]
fn a_tap_on_a_button_is_not_a_gameplay_tap() {
    let (mut app, button) = fire_app();
    let mut gestures = app.world().resource::<Messages<GestureEvent>>().get_cursor();
    let mut ui_cursor = app.world().resource::<Messages<UiEvent>>().get_cursor();

    write_touch(&mut app, 1, TouchPhase::Started, 50.0, 20.0);
    app.update();
    write_touch(&mut app, 1, TouchPhase::Ended, 50.0, 20.0);
    app.update();
    app.update();
    let on_button = drain(&app, &mut gestures);
    let clicks: Vec<Entity> = drain(&app, &mut ui_cursor)
        .into_iter()
        .filter(|e| e.kind == UiEventKind::Click)
        .map(|e| e.target)
        .collect();
    assert_eq!(clicks, vec![button], "the tap clicks the button");
    assert_eq!(
        taps(&on_button),
        0,
        "a tap the UI took is not a gameplay tap: {on_button:?}"
    );

    write_touch(&mut app, 2, TouchPhase::Started, 400.0, 300.0);
    app.update();
    write_touch(&mut app, 2, TouchPhase::Ended, 400.0, 300.0);
    app.update();
    app.update();
    let off_button = drain(&app, &mut gestures);
    assert_eq!(
        taps(&off_button),
        1,
        "off the button the tap is gameplay's: {off_button:?}"
    );
}

/// Item 3, ownership is decided at touch-down: a swipe that starts on a button is the UI's (no
/// gameplay swipe), one that starts on empty space and ends on the button is gameplay's, and
/// `ui.pointer_gate`'s source (`UiPointerGate::ui_touches`) lists the finger only while it is the UI's.
#[test]
fn a_swipe_belongs_to_where_it_started() {
    let (mut app, _button) = fire_app();
    let mut gestures = app.world().resource::<Messages<GestureEvent>>().get_cursor();
    let swipes = |events: &[GestureEvent]| {
        events
            .iter()
            .filter(|e| matches!(e, GestureEvent::Swipe { .. }))
            .count()
    };

    write_touch(&mut app, 7, TouchPhase::Started, 10.0, 20.0);
    app.update();
    assert_eq!(
        app.world().resource::<UiPointerGate>().ui_touches,
        vec![7],
        "the finger on the button is listed"
    );
    assert!(app.world().resource::<Touches>().ui_owned(7));
    write_touch(&mut app, 7, TouchPhase::Moved, 90.0, 20.0);
    app.update();
    write_touch(&mut app, 7, TouchPhase::Ended, 90.0, 20.0);
    app.update();
    app.update();
    assert!(
        app.world().resource::<UiPointerGate>().ui_touches.is_empty(),
        "a lifted finger leaves the list"
    );
    let on_button = drain(&app, &mut gestures);
    assert_eq!(swipes(&on_button), 0, "{on_button:?}");

    write_touch(&mut app, 8, TouchPhase::Started, 300.0, 20.0);
    app.update();
    assert!(app.world().resource::<UiPointerGate>().ui_touches.is_empty());
    write_touch(&mut app, 8, TouchPhase::Moved, 50.0, 20.0);
    app.update();
    write_touch(&mut app, 8, TouchPhase::Ended, 50.0, 20.0);
    app.update();
    app.update();
    let onto_button = drain(&app, &mut gestures);
    assert_eq!(swipes(&onto_button), 1, "{onto_button:?}");
}
