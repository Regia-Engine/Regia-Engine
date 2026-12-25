// SPDX-License-Identifier: MPL-2.0
//! UI hops on the input route trace (spec 11 § 11, ADR-16405).
//!
//! Action evaluation records the pointer gate and the contexts. This system runs after focus
//! navigation and writes the layer and focus hops from the same facts that pass used: the top
//! input layer does not stop the action map, and focus took a physical only when it would have
//! navigated on it. The flags focus clears at the end of its pass are not read here.

use regia_app::prelude::*;
use regia_input::{
    Actions, Gamepads, InputConfig, InputContexts, InputRebinder, InputSource, Keyboard, RouteTrace,
    UiFrameNote, gamepad_axis_label, gamepad_button_label,
};
use regia_platform::{GamepadAxis, GamepadButton};

use crate::a11y::Accessible;
use crate::focus::{self, FocusState, MenuNavState};
use crate::layers::{InputLayers, LayerInputMode};

/// Navigation buttons the gamepad focus path takes on a press edge.
const NAV_BUTTONS: &[GamepadButton] = &[
    GamepadButton::South,
    GamepadButton::East,
    GamepadButton::LeftShoulder,
    GamepadButton::RightShoulder,
    GamepadButton::DPadUp,
    GamepadButton::DPadDown,
    GamepadButton::DPadLeft,
    GamepadButton::DPadRight,
];

/// `Update`, after [`focus::ui_focus_navigation`]: annotate this frame's route records.
///
/// Returns immediately while the trace is off, before any device scan.
pub fn annotate_route_trace(
    mut trace: Option<ResMut<RouteTrace>>,
    time: Option<Res<Time>>,
    layers: Option<Res<InputLayers>>,
    focus: Option<Res<FocusState>>,
    keyboard: Option<Res<Keyboard>>,
    gamepads: Option<Res<Gamepads>>,
    actions: Option<Res<Actions>>,
    config: Option<Res<InputConfig>>,
    contexts: Option<Res<InputContexts>>,
    rebinder: Option<Res<InputRebinder>>,
    menu: Option<Res<MenuNavState>>,
    labels: Query<&Accessible>,
) {
    let Some(trace) = trace.as_deref_mut() else {
        return;
    };
    if !trace.enabled() {
        return;
    }
    let Some(time) = time else {
        return;
    };
    let _span = tracing::trace_span!("input_route_ui").entered();
    let mode = layers
        .as_ref()
        .map(|layers| layers.mode())
        .unwrap_or(LayerInputMode::UiAndGame);
    let layer_entity = layers.as_ref().and_then(|layers| layers.top_root());
    let layer_name = layer_entity
        .and_then(|entity| accessible_label(&labels, entity))
        .unwrap_or_else(|| "layer".to_owned());
    let widget = focus.as_ref().and_then(|focus| focus.focused);
    let focus_name = widget
        .and_then(|entity| accessible_label(&labels, entity))
        .unwrap_or_else(|| "widget".to_owned());
    let note = UiFrameNote {
        layer_name,
        mode: mode.name().to_owned(),
        focus_name,
        widget: widget.map(|entity| entity.to_bits()),
        focus_physicals: focus_physicals(
            mode,
            rebinder.as_deref(),
            menu.as_deref(),
            keyboard.as_deref(),
            gamepads.as_deref(),
            actions.as_deref(),
            config.as_deref(),
            contexts.as_deref(),
        ),
    };
    trace.annotate_ui(time.frame_count(), &note);
}

fn accessible_label(labels: &Query<&Accessible>, entity: Entity) -> Option<String> {
    labels
        .get(entity)
        .ok()
        .and_then(|accessible| accessible.label.clone())
}

fn focus_physicals(
    mode: LayerInputMode,
    rebinder: Option<&InputRebinder>,
    menu: Option<&MenuNavState>,
    keyboard: Option<&Keyboard>,
    gamepads: Option<&Gamepads>,
    actions: Option<&Actions>,
    config: Option<&InputConfig>,
    contexts: Option<&InputContexts>,
) -> Vec<String> {
    if mode == LayerInputMode::GameOnly {
        return Vec::new();
    }
    if rebinder.is_some_and(|rebinder| rebinder.pending().is_some() || rebinder.click_guard()) {
        return Vec::new();
    }
    let mut names = Vec::new();
    let menu_drives = focus::menu_context_active(config, contexts) && menu.is_some_and(MenuNavState::active);
    if menu_drives
        && let (Some(actions), Some(config)) = (actions, config)
        && let Some(menu_context) = config.contexts.get(regia_input::MENU_CONTEXT)
    {
        for binding in &menu_context.bindings {
            if actions.just_pressed_this_frame(&binding.action) {
                names.extend(pressed_physicals(&binding.input, keyboard, gamepads));
            }
        }
    } else if !menu_drives {
        if let Some(keyboard) = keyboard {
            for name in keyboard.just_pressed_names() {
                if focus::key_named(&name).is_some() {
                    names.push(name);
                }
            }
        }
        if let Some(gamepads) = gamepads {
            for (id, pad) in gamepads.pads() {
                for button in NAV_BUTTONS {
                    if pad.just_pressed(*button) {
                        names.push(format!("pad{id}:{}", gamepad_button_label(*button)));
                    }
                }
                for axis in [GamepadAxis::LeftStickX, GamepadAxis::LeftStickY] {
                    let value = pad.axis(axis);
                    if value.abs() > 0.5 {
                        // A crossing is the edge the trace stored. A held stick is not an edge,
                        // and the record's physical is only present on the crossing frame, so
                        // listing it on later frames matches nothing.
                        names.push(format!("pad{id}:{}", gamepad_axis_label(axis)));
                    }
                }
            }
        }
    }
    names.sort();
    names.dedup();
    names
}

fn pressed_physicals(
    source: &InputSource,
    keyboard: Option<&Keyboard>,
    gamepads: Option<&Gamepads>,
) -> Vec<String> {
    match source {
        InputSource::Key(key) => {
            let name = key.as_str();
            if keyboard.is_some_and(|keyboard| keyboard.just_pressed(name)) {
                vec![name.to_owned()]
            } else {
                Vec::new()
            }
        }
        InputSource::GamepadButton(button) => gamepads
            .into_iter()
            .flat_map(|gamepads| gamepads.pads())
            .filter(|(_, pad)| pad.just_pressed(*button))
            .map(|(id, _)| format!("pad{id}:{}", gamepad_button_label(*button)))
            .collect(),
        InputSource::MouseButton(_) => Vec::new(),
        _ => Vec::new(),
    }
}
