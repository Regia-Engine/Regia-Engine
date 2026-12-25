// SPDX-License-Identifier: MPL-2.0
//! Joystick elements outside the standard gamepad layout, bound by native code (ADR-16514):
//! the RON form of a `Raw` binding, and a rebind capture that records a raw axis.
//! Deterministic: fixed 60 Hz frames, no sleeps.

use std::time::Duration;

use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_input::{DEFAULT_DEAD_ZONE, RebindMode, RebindSlot, binding_label_in, start_rebind_slot};
use regia_platform::{GamepadAxis, GamepadAxisChanged, GamepadButton, GamepadConnected};

const THROTTLE: u32 = 0x23;
const BASE_BUTTON: u32 = 0x2c;

fn config() -> InputConfig {
    InputConfig::new()
        .action("Throttle", ActionKind::Axis1D)
        .action("Fire", ActionKind::Button)
        .binding(Binding::new(
            "Throttle",
            InputSource::keys2d("", "", "KeyQ", "KeyE"),
        ))
        .binding(Binding::new(
            "Fire",
            InputSource::gamepad_button(GamepadButton::Raw(BASE_BUTTON)),
        ))
}

#[test]
fn a_raw_binding_round_trips_through_ron_with_its_code() {
    let config = config().binding(Binding::new(
        "Throttle",
        InputSource::gamepad_axis(GamepadAxis::Raw(THROTTLE)),
    ));
    let text = config.try_to_ron().expect("serializes");
    assert!(text.contains("Raw(35)"), "{text}");
    assert!(text.contains("Raw(44)"), "{text}");
    let back = InputConfig::from_ron(&text).expect("parses");
    assert_eq!(back, config);
}

#[test]
fn a_rebind_capture_records_a_raw_axis_and_the_action_reads_it() {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
        1.0 / 60.0,
    )));
    app.add_plugins(InputPlugin::new(config()));
    app.world_mut().write_message(GamepadConnected {
        device: 1,
        name: "test stick".into(),
    });
    app.update();

    start_rebind_slot(
        app.world_mut(),
        "Gameplay",
        "Throttle",
        RebindMode::Single,
        RebindSlot::Gamepad,
    )
    .expect("starts");
    app.update();
    app.world_mut().write_message(GamepadAxisChanged {
        device: 1,
        axis: GamepadAxis::Raw(THROTTLE),
        value: 0.9,
    });
    app.update();
    assert!(
        app.world().resource::<InputRebinder>().pending().is_none(),
        "the raw axis completes the capture"
    );
    let live = app.world().resource::<InputConfig>();
    assert_eq!(
        binding_label_in(live, "Gameplay", "Throttle", RebindSlot::Gamepad).as_deref(),
        Some("Axis 0x23")
    );
    assert_eq!(
        binding_label_in(live, "Gameplay", "Throttle", RebindSlot::KeyboardMouse).as_deref(),
        Some("Q/E"),
        "the keyboard binding stays"
    );

    app.world_mut().write_message(GamepadAxisChanged {
        device: 1,
        axis: GamepadAxis::Raw(THROTTLE),
        value: -0.25,
    });
    app.update();
    // The capture gives the raw axis the default axial dead zone, which rescales the value
    // between the zone edge and full scale.
    let expected = -(0.25 - DEFAULT_DEAD_ZONE) / (1.0 - DEFAULT_DEAD_ZONE);
    let throttle = app.world().resource::<Actions>().axis1d("Throttle");
    assert!((throttle - expected).abs() < 1e-6, "{throttle} vs {expected}");
}
