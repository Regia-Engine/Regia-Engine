// SPDX-License-Identifier: MPL-2.0
//! Route-trace ring (spec 11 § 11, ADR-16405): edges recorded from the evaluation that already
//! runs, with no records and no buffer while recording is off.

use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_input::prelude::*;
use regia_input::{
    InputContext, InputInjection, PointerClaims, RouteHop, RouteRecord, RouteTrace, TraceDevice,
    UiPointerGate, bound_physicals, concerns_action,
};
use regia_platform::{
    ButtonState, GamepadAxis, GamepadAxisChanged, GamepadButton, GamepadButtonChanged, GamepadConnected,
    KeyboardInput, MouseButton, MouseButtonInput,
};

fn input_app(config: InputConfig) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
        1.0 / 60.0,
    )));
    app.add_plugins(InputPlugin::new(config));
    app
}

fn enable(app: &mut App, window: u64) {
    app.world_mut().resource_mut::<RouteTrace>().enable(window, None);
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

fn send_mouse(app: &mut App, button: MouseButton, state: ButtonState) {
    app.world_mut().write_message(MouseButtonInput {
        window: Entity::PLACEHOLDER,
        button,
        state,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

fn connect_pad(app: &mut App, id: u64) {
    app.world_mut().write_message(GamepadConnected {
        device: id,
        name: "Test Pad".into(),
    });
}

fn pad_button(app: &mut App, id: u64, button: GamepadButton, value: f32) {
    app.world_mut().write_message(GamepadButtonChanged {
        device: id,
        button,
        state: if value > 0.5 {
            ButtonState::Pressed
        } else {
            ButtonState::Released
        },
        value,
    });
}

fn pad_axis(app: &mut App, id: u64, axis: GamepadAxis, value: f32) {
    app.world_mut().write_message(GamepadAxisChanged {
        device: id,
        axis,
        value,
    });
}

fn records(app: &App) -> Vec<RouteRecord> {
    app.world().resource::<RouteTrace>().records().to_vec()
}

fn hop<'a>(record: &'a RouteRecord, stage: &str, name: &str) -> &'a RouteHop {
    record
        .route
        .iter()
        .find(|item| item.stage == stage && item.name == name)
        .unwrap_or_else(|| panic!("no {stage} hop named {name} in {record:?}"))
}

fn jump_config() -> InputConfig {
    InputConfig::new()
        .action("Jump", ActionKind::Button)
        .binding(Binding::new("Jump", InputSource::key("Space")))
}

fn menu_over_gameplay() -> InputConfig {
    InputConfig::new()
        .action("Confirm", ActionKind::Button)
        .action("Jump", ActionKind::Button)
        .context(
            "Menu",
            InputContext::consuming(10).with_binding(Binding::new("Confirm", InputSource::key("KeyJ"))),
        )
        .context(
            "Gameplay",
            InputContext::new(0).with_binding(Binding::new("Jump", InputSource::key("KeyJ"))),
        )
}

#[test]
fn menu_consumes_the_key_until_it_is_disabled() {
    let mut app = input_app(menu_over_gameplay());
    app.world_mut().resource_mut::<InputContexts>().push(0, "Menu");
    enable(&mut app, 600);
    send_key(&mut app, "KeyJ", ButtonState::Pressed);
    app.update();
    let found = records(&app);
    assert_eq!(found.len(), 1, "{found:?}");
    let record = &found[0];
    assert_eq!(record.device, "keyboard");
    assert_eq!(record.physical, "KeyJ");
    assert_eq!(record.edge, "pressed");
    assert_eq!(record.step, 0);
    assert_eq!(record.action.as_deref(), Some("Confirm"));
    assert_eq!(hop(record, "pointer_gate", "").result, "passed");
    assert_eq!(hop(record, "context", "Menu").result, "matched");
    assert_eq!(hop(record, "context", "Menu").priority, Some(10));
    assert_eq!(
        hop(record, "context", "Gameplay").result,
        "blocked_by_consume_lower"
    );
    assert_eq!(hop(record, "action", "Confirm").result, "started");
    assert_eq!(
        record.consumer.as_ref().map(|c| c.stage.as_str()),
        Some("context")
    );
    assert_eq!(record.consumer.as_ref().map(|c| c.name.as_str()), Some("Menu"));
    assert!(concerns_action(
        record,
        "Jump",
        app.world().resource::<InputConfig>()
    ));

    app.world_mut().resource_mut::<InputContexts>().pop(0, "Menu");
    send_key(&mut app, "KeyJ", ButtonState::Released);
    app.update();
    send_key(&mut app, "KeyJ", ButtonState::Pressed);
    app.update();
    let found = records(&app);
    let pressed = found
        .iter()
        .rev()
        .find(|record| record.edge == "pressed")
        .expect("second press");
    assert_eq!(pressed.action.as_deref(), Some("Jump"));
    assert_eq!(hop(pressed, "context", "Gameplay").result, "matched");
    assert!(pressed.route.iter().all(|item| item.name != "Menu"));
}

#[test]
fn recording_off_keeps_an_empty_buffer_across_a_thousand_edges() {
    let mut app = input_app(jump_config());
    for index in 0..500 {
        let name = format!("Key{index}");
        send_key(&mut app, &name, ButtonState::Pressed);
        send_key(&mut app, &name, ButtonState::Released);
    }
    app.update();
    let trace = app.world().resource::<RouteTrace>();
    assert!(!trace.enabled());
    assert!(trace.records().is_empty());
    assert_eq!(trace.record_capacity(), 0);
    assert_eq!(trace.axis_tracked(), 0);
}

#[test]
fn the_same_sequence_records_the_same_rows_twice() {
    fn run() -> Vec<RouteRecord> {
        let mut app = input_app(jump_config());
        enable(&mut app, 600);
        for name in ["KeyZ", "KeyA", "KeyM"] {
            send_key(&mut app, name, ButtonState::Pressed);
        }
        app.update();
        records(&app)
    }
    let first = run();
    let second = run();
    assert_eq!(first.len(), 3);
    assert_eq!(first, second);
    assert_eq!(
        first
            .iter()
            .map(|record| record.physical.as_str())
            .collect::<Vec<_>>(),
        vec!["KeyA", "KeyM", "KeyZ"]
    );
}

#[test]
fn a_release_is_an_edge_and_an_unbound_key_has_no_consumer() {
    let mut app = input_app(jump_config());
    enable(&mut app, 600);
    send_key(&mut app, "Space", ButtonState::Pressed);
    app.update();
    send_key(&mut app, "Space", ButtonState::Released);
    app.update();
    let found = records(&app);
    assert_eq!(found.len(), 2);
    assert_eq!(found[1].edge, "released");
    assert_eq!(found[1].action.as_deref(), Some("Jump"));
    assert_eq!(hop(&found[1], "context", "Gameplay").result, "matched");
    assert_eq!(hop(&found[1], "action", "Jump").result, "completed");

    send_key(&mut app, "KeyZ", ButtonState::Pressed);
    app.update();
    let unbound = records(&app)
        .into_iter()
        .find(|record| record.physical == "KeyZ")
        .expect("KeyZ");
    assert!(unbound.action.is_none());
    assert!(unbound.consumer.is_none());
    assert_eq!(hop(&unbound, "context", "Gameplay").result, "unbound");
    assert!(unbound.route.iter().all(|item| item.stage != "action"));
}

#[test]
fn the_pointer_gate_hides_gameplay_and_claims_hide_every_context() {
    let config = InputConfig::new()
        .action("Confirm", ActionKind::Button)
        .action("Fire", ActionKind::Button)
        .context(
            "Menu",
            InputContext::new(10).with_binding(Binding::new(
                "Confirm",
                InputSource::mouse_button(MouseButton::Left),
            )),
        )
        .binding(Binding::new("Fire", InputSource::mouse_button(MouseButton::Left)));
    let mut app = input_app(config);
    app.world_mut().resource_mut::<InputContexts>().push(0, "Menu");
    app.world_mut().resource_mut::<UiPointerGate>().ui_consumed = true;
    enable(&mut app, 600);
    send_mouse(&mut app, MouseButton::Left, ButtonState::Pressed);
    app.update();
    let record = records(&app).pop().expect("mouse edge");
    assert_eq!(record.physical, "mouse:left");
    assert_eq!(hop(&record, "pointer_gate", "").result, "consumed");
    assert_eq!(hop(&record, "context", "Menu").result, "matched");
    assert_eq!(hop(&record, "context", "Gameplay").result, "not_reached");
    assert_eq!(record.consumer.as_ref().map(|c| c.name.as_str()), Some("Menu"));

    app.world_mut().resource_mut::<UiPointerGate>().ui_consumed = false;
    app.world_mut()
        .resource_mut::<PointerClaims>()
        .claim(MouseButton::Left);
    send_mouse(&mut app, MouseButton::Left, ButtonState::Released);
    app.update();
    send_mouse(&mut app, MouseButton::Left, ButtonState::Pressed);
    app.update();
    let claimed = records(&app)
        .into_iter()
        .rev()
        .find(|record| record.edge == "pressed" && record.physical == "mouse:left")
        .expect("claimed press");
    assert_eq!(hop(&claimed, "context", "Menu").result, "not_reached");
    assert_eq!(hop(&claimed, "context", "Gameplay").result, "not_reached");
    assert_eq!(
        claimed.consumer.as_ref().map(|c| c.stage.as_str()),
        Some("pointer_gate")
    );
    assert!(claimed.action.is_none());
}

#[test]
fn a_stick_crossing_is_recorded_once_until_it_returns() {
    let config = InputConfig::new()
        .action("Move", ActionKind::Axis2D)
        .binding(Binding::new(
            "Move",
            InputSource::gamepad_stick(regia_input::Stick::Left),
        ));
    let mut app = input_app(config);
    enable(&mut app, 600);
    connect_pad(&mut app, 0);
    pad_axis(&mut app, 0, GamepadAxis::LeftStickX, 0.8);
    app.update();
    let first = records(&app);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].physical, "pad0:LeftStickX");
    assert_eq!(first[0].edge, "pressed");
    assert_eq!(first[0].action.as_deref(), Some("Move"));
    assert_eq!(app.world().resource::<RouteTrace>().axis_tracked(), 1);

    pad_axis(&mut app, 0, GamepadAxis::LeftStickX, 0.9);
    app.update();
    assert_eq!(records(&app).len(), 1, "still held is not a new edge");

    pad_axis(&mut app, 0, GamepadAxis::LeftStickX, 0.1);
    app.update();
    let found = records(&app);
    assert_eq!(found.len(), 2);
    assert_eq!(found[1].edge, "released");
    assert_eq!(app.world().resource::<RouteTrace>().axis_tracked(), 0);
}

#[test]
fn the_device_filter_drops_keyboard_and_a_window_of_one_drops_the_older_frame() {
    let mut app = input_app(jump_config());
    app.world_mut()
        .resource_mut::<RouteTrace>()
        .enable(1, Some(&[TraceDevice::Gamepad]));
    send_key(&mut app, "Space", ButtonState::Pressed);
    connect_pad(&mut app, 3);
    pad_button(&mut app, 3, GamepadButton::South, 1.0);
    app.update();
    let found = records(&app);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].physical, "pad3:South");
    let first_frame = found[0].frame;

    app.world_mut().resource_mut::<RouteTrace>().enable(1, None);
    pad_button(&mut app, 3, GamepadButton::South, 0.0);
    app.update();
    send_key(&mut app, "KeyQ", ButtonState::Pressed);
    app.update();
    let found = records(&app);
    assert!(
        found.iter().all(|record| record.frame != first_frame),
        "{found:?}"
    );
    assert!(found.iter().any(|record| record.physical == "KeyQ"));
}

#[test]
fn disable_drops_the_buffer() {
    let mut app = input_app(jump_config());
    enable(&mut app, 600);
    send_key(&mut app, "Space", ButtonState::Pressed);
    app.update();
    assert_eq!(records(&app).len(), 1);
    app.world_mut().resource_mut::<RouteTrace>().disable();
    let trace = app.world().resource::<RouteTrace>();
    assert!(!trace.enabled());
    assert!(trace.records().is_empty());
    assert_eq!(trace.record_capacity(), 0);
    assert_eq!(trace.axis_tracked(), 0);
}

#[test]
fn injection_is_its_own_edge_when_the_context_is_off() {
    let mut app = input_app(jump_config());
    app.world_mut().resource_mut::<InputContexts>().pop(0, "Gameplay");
    enable(&mut app, 600);
    app.update();
    let frame = app.world().resource::<Time>().frame_count();
    app.world_mut()
        .resource_mut::<InputInjection>()
        .schedule("Jump", Vec3::X, frame + 1, 1);
    app.update();
    let found = records(&app);
    let inject = found
        .iter()
        .find(|record| record.device == "inject")
        .expect("inject edge");
    assert_eq!(inject.physical, "inject:Jump");
    assert_eq!(inject.edge, "pressed");
    assert_eq!(inject.action.as_deref(), Some("Jump"));
    assert!(inject.consumer.is_none());
    assert!(
        inject.route.iter().all(|item| item.name != "Gameplay"),
        "a disabled context is absent, not a hop: {inject:?}"
    );
    assert_eq!(
        bound_physicals(app.world().resource::<InputConfig>(), "Jump"),
        vec!["Space".to_owned()]
    );
}
