// SPDX-License-Identifier: MPL-2.0
//! `InputPlugin::without_devices` (ADR-14498): an app whose pads arrive another way installs the
//! whole input layer without opening the OS gamepad backend or the SpaceMouse, and still reads
//! keyboard and mouse.
//!
//! One test function only: [`regia_input::os_gamepad_backend_opens`] is a process-wide count, so a
//! second test building `InputPlugin::new` in parallel in this binary would move it.

use std::time::Duration;

use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_platform::{ButtonState, KeyboardInput, MouseButton, MouseButtonInput, MouseMotion};

fn config() -> InputConfig {
    InputConfig::new()
        .action("Jump", ActionKind::Button)
        .action("Fire", ActionKind::Button)
        .binding(Binding::new("Jump", InputSource::key("Space")))
        .binding(Binding::new("Fire", InputSource::mouse_button(MouseButton::Left)))
}

fn key(app: &mut App, state: ButtonState) {
    app.world_mut().write_message(KeyboardInput {
        window: Entity::PLACEHOLDER,
        physical_key: "Space".into(),
        logical_key: " ".into(),
        state,
        repeat: false,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

#[test]
fn without_devices_opens_no_backend_and_still_reads_keyboard_and_mouse() {
    let before = regia_input::os_gamepad_backend_opens();

    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.add_plugins(InputPlugin::without_devices(config()));
    assert!(!InputPlugin::without_devices(config()).devices());
    app.update();
    assert_eq!(
        regia_input::os_gamepad_backend_opens(),
        before,
        "a device-less input layer opened the OS gamepad backend"
    );
    #[cfg(all(feature = "devices", not(any(target_os = "android", target_arch = "wasm32"))))]
    assert!(
        !app.has_plugin(std::any::type_name::<regia_input::spacemouse::SpaceMousePlugin>()),
        "a device-less input layer added the SpaceMouse plugin"
    );

    // Keyboard and mouse still reach the device state and the actions.
    key(&mut app, ButtonState::Pressed);
    app.world_mut().write_message(MouseButtonInput {
        window: Entity::PLACEHOLDER,
        button: MouseButton::Left,
        state: ButtonState::Pressed,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
    app.world_mut().write_message(MouseMotion {
        delta: (3.0, -2.0),
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
    app.update();
    assert!(app.world().resource::<Keyboard>().just_pressed("Space"));
    assert!(app.world().resource::<Mouse>().just_pressed(MouseButton::Left));
    let actions = app.world().resource::<Actions>();
    assert!(actions.pressed("Jump"));
    assert!(actions.pressed("Fire"));

    // Pads injected as platform messages still reach `Gamepads` without a backend.
    app.world_mut().write_message(regia_platform::GamepadConnected {
        device: 7,
        name: "injected".into(),
    });
    app.update();
    assert_eq!(app.world().resource::<Gamepads>().name(7), Some("injected"));
    assert_eq!(regia_input::os_gamepad_backend_opens(), before);

    // Control: the default plugin does try the backend in a desktop `devices` build, so the
    // count above can move (gilrs may still fail to start on a host without udev; the attempt is
    // counted either way). Android, iOS and the browser never call `gilrs::Gilrs::new`.
    #[cfg(all(
        feature = "devices",
        any(target_os = "linux", target_os = "freebsd", target_os = "macos", windows)
    ))]
    {
        let mut with_devices = App::new();
        with_devices.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        with_devices.add_plugins(InputPlugin::new(config()));
        assert!(InputPlugin::new(config()).devices());
        let env = regia_core::brand::env_var(regia_input::GAMEPADS_ENV).ok();
        let expected = if regia_input::gamepads_off(env.as_deref()) {
            before
        } else {
            before + 1
        };
        assert_eq!(regia_input::os_gamepad_backend_opens(), expected);
    }
}
