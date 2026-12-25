// SPDX-License-Identifier: MPL-2.0
//! A scripted edge through UI focus, the action map and the gameplay consumer (spec 11 § 11,
//! ADR-16405). The layer does not rewrite a matched context.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_input::prelude::*;
use regia_input::{InputContext, InputInjection, RouteTrace};
use regia_platform::{ButtonState, GamepadButton, GamepadButtonChanged, GamepadConnected, KeyboardInput};
use regia_ui::a11y::Accessible;
use regia_ui::focus::FocusState;
use regia_ui::layers::{InputLayer, LayerInputMode};
use regia_ui::prelude::*;

fn app(config: InputConfig) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
        1.0 / 60.0,
    )));
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::KeyboardInput>()
        .add_message::<regia_platform::ImeEvent>();
    app.add_plugins(InputPlugin::new(config));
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

fn layer(app: &mut App, label: &str, mode: LayerInputMode) -> Entity {
    app.world_mut()
        .spawn((InputLayer { mode }, Accessible::default().with_label(label)))
        .id()
}

fn overlay_config() -> InputConfig {
    InputConfig::new()
        .action("Confirm", ActionKind::Button)
        .action("Jump", ActionKind::Button)
        .context(
            "Overlay",
            InputContext::consuming(10).with_binding(Binding::new("Confirm", InputSource::key("Space"))),
        )
        .context(
            "Gameplay",
            InputContext::new(0).with_binding(Binding::new("Jump", InputSource::key("Space"))),
        )
}

#[test]
fn focus_and_the_action_map_both_see_space() {
    let mut app = app(overlay_config());
    app.world_mut().resource_mut::<InputContexts>().push(0, "Overlay");
    layer(&mut app, "ConfirmDialog", LayerInputMode::UiOnly);
    // The labeled widget is not in a focus scope, so navigation clears it before the
    // annotator reads FocusState. The hop then uses the fallback name and no widget id.
    let widget = app.world_mut().spawn(Accessible::default().with_label("Ok")).id();
    app.world_mut().resource_mut::<FocusState>().focused = Some(widget);
    app.world_mut().resource_mut::<RouteTrace>().enable(600, None);
    send_key(&mut app, "Space", ButtonState::Pressed);
    app.update();
    assert!(app.world().resource::<FocusState>().focused.is_none());
    let found = app.world().resource::<RouteTrace>().records().to_vec();
    let record = found
        .iter()
        .find(|record| record.physical == "Space")
        .expect("space");
    let hop = |stage: &str, name: &str| {
        record
            .route
            .iter()
            .find(|item| item.stage == stage && item.name == name)
            .unwrap_or_else(|| panic!("missing {stage} {name} in {record:?}"))
    };
    assert_eq!(hop("pointer_gate", "").result, "passed");
    assert_eq!(hop("ui_layer", "ConfirmDialog").result, "passed");
    assert_eq!(hop("ui_layer", "ConfirmDialog").mode.as_deref(), Some("ui_only"));
    assert_eq!(hop("ui_focus", "widget").result, "consumed");
    assert_eq!(hop("ui_focus", "widget").widget, None);
    assert_eq!(hop("context", "Overlay").result, "matched");
    assert_eq!(hop("context", "Gameplay").result, "blocked_by_consume_lower");
    assert_eq!(hop("action", "Confirm").result, "started");
    assert_eq!(record.action.as_deref(), Some("Confirm"));
    assert_eq!(record.consumer.as_ref().map(|c| c.name.as_str()), Some("Overlay"));
}

#[test]
fn game_only_leaves_gamepad_south_with_gameplay() {
    let mut app = app(InputConfig::new()
        .action("Jump", ActionKind::Button)
        .binding(Binding::new(
            "Jump",
            InputSource::gamepad_button(GamepadButton::South),
        )));
    layer(&mut app, "HUD", LayerInputMode::GameOnly);
    app.world_mut().resource_mut::<RouteTrace>().enable(600, None);
    app.world_mut().write_message(GamepadConnected {
        device: 0,
        name: "Test Pad".into(),
    });
    app.world_mut().write_message(GamepadButtonChanged {
        device: 0,
        button: GamepadButton::South,
        state: ButtonState::Pressed,
        value: 1.0,
    });
    app.update();
    let found = app.world().resource::<RouteTrace>().records().to_vec();
    let record = found
        .iter()
        .find(|record| record.physical == "pad0:South")
        .expect("south");
    let hop = |stage: &str, name: &str| {
        record
            .route
            .iter()
            .find(|item| item.stage == stage && item.name == name)
            .unwrap_or_else(|| panic!("missing {stage} {name} in {record:?}"))
    };
    assert_eq!(hop("ui_layer", "HUD").result, "passed");
    assert_eq!(hop("ui_layer", "HUD").mode.as_deref(), Some("game_only"));
    assert_eq!(hop("ui_focus", "widget").result, "passed");
    assert_eq!(hop("context", "Gameplay").result, "matched");
    assert_eq!(record.action.as_deref(), Some("Jump"));
    assert_eq!(
        record.consumer.as_ref().map(|c| c.stage.as_str()),
        Some("context")
    );
}

#[test]
fn a_paused_injection_names_the_layer_and_omits_gameplay() {
    let mut app = app(InputConfig::new()
        .action("Jump", ActionKind::Button)
        .binding(Binding::new("Jump", InputSource::key("Space"))));
    app.world_mut().resource_mut::<InputContexts>().pop(0, "Gameplay");
    layer(&mut app, "PauseMenu", LayerInputMode::UiOnly);
    app.world_mut().resource_mut::<RouteTrace>().enable(600, None);
    app.update();
    let frame = app.world().resource::<Time>().frame_count();
    app.world_mut()
        .resource_mut::<InputInjection>()
        .schedule("Jump", Vec3::X, frame + 1, 1);
    app.update();
    let paused = app
        .world()
        .resource::<RouteTrace>()
        .records()
        .iter()
        .find(|record| record.physical == "inject:Jump" && record.edge == "pressed")
        .expect("paused inject")
        .clone();
    assert!(
        paused.route.iter().all(|item| item.name != "Gameplay"),
        "{paused:?}"
    );
    let layer_hop = paused
        .route
        .iter()
        .find(|item| item.stage == "ui_layer")
        .expect("layer");
    assert_eq!(layer_hop.name, "PauseMenu");
    assert_eq!(layer_hop.result, "passed");
    assert_eq!(layer_hop.mode.as_deref(), Some("ui_only"));
    assert_eq!(paused.action.as_deref(), Some("Jump"));

    app.world_mut()
        .resource_mut::<InputContexts>()
        .push(0, "Gameplay");
    // The one-frame injection ends on the next update, then a new one starts the update after.
    app.update();
    let frame = app.world().resource::<Time>().frame_count();
    app.world_mut()
        .resource_mut::<InputInjection>()
        .schedule("Jump", Vec3::X, frame + 1, 1);
    app.update();
    let resumed = app
        .world()
        .resource::<RouteTrace>()
        .records()
        .iter()
        .rfind(|record| record.physical == "inject:Jump" && record.edge == "pressed")
        .expect("resumed inject")
        .clone();
    assert!(
        resumed
            .route
            .iter()
            .any(|item| item.stage == "context" && item.name == "Gameplay"),
        "{resumed:?}"
    );
    assert_eq!(resumed.action.as_deref(), Some("Jump"));
}
