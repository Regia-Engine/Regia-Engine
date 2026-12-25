// SPDX-License-Identifier: MPL-2.0
//! `InputPlugin::without_devices` (ADR-16463): a headless app gets every input message,
//! resource, set and evaluation schedule but opens no OS device backend, so building many apps in
//! one process does not grow the open descriptor count. (Each gilrs context on Linux starts a
//! hotplug thread holding a netlink socket or inotify descriptor and an `eventfd` that outlive
//! the app.)
//!
//! This file is its own test binary with one descriptor-counting test, so no other test opens
//! descriptors at the same time.

use std::time::Duration;

use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_input::{GamepadBackendState, InputDeviceStatus};

/// A config with one key-bound button.
fn config() -> InputConfig {
    InputConfig::new()
        .action("Jump", ActionKind::Button)
        .binding(Binding::new("Jump", InputSource::key("Space")))
}

/// Open descriptors of this process (`/proc/self/fd`, minus the one `read_dir` holds).
#[cfg(target_os = "linux")]
fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|dir| dir.count().saturating_sub(1))
        .unwrap_or(0)
}

#[cfg(target_os = "linux")]
#[test]
fn three_hundred_headless_apps_do_not_grow_the_descriptor_count() {
    // Warm-up: the first app may open process-wide state (task pools, the tracing dispatcher).
    for _ in 0..3 {
        let mut app = App::new();
        app.add_plugins(InputPlugin::without_devices(config()));
        app.update();
    }
    let before = open_fds();
    for _ in 0..300 {
        let mut app = App::new();
        app.add_plugins(InputPlugin::without_devices(config()));
        app.update();
        app.update();
    }
    let after = open_fds();
    assert!(
        after <= before,
        "300 headless apps grew the open descriptors from {before} to {after}"
    );
}

#[test]
fn without_devices_wires_the_action_layer_and_reports_no_backend() {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
        1.0 / 60.0,
    )));
    app.add_plugins(InputPlugin::without_devices(config()));
    app.update();
    let status = *app.world().resource::<InputDeviceStatus>();
    assert_eq!(
        status,
        InputDeviceStatus {
            devices: false,
            gamepad_backend: GamepadBackendState::None,
            spacemouse: false,
        }
    );
    assert!(app.world().contains_resource::<Actions>());
    assert!(app.world().contains_resource::<Keyboard>());
    assert!(app.world().contains_resource::<Gamepads>());

    // The action layer evaluates: a Space press reaches `Jump`.
    app.world_mut().write_message(regia_platform::KeyboardInput {
        window: Entity::PLACEHOLDER,
        physical_key: "Space".into(),
        logical_key: " ".into(),
        state: regia_platform::ButtonState::Pressed,
        repeat: false,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
    app.update();
    assert!(app.world().resource::<Keyboard>().pressed("Space"));
    assert!(app.world().resource::<Actions>().pressed("Jump"));

    // `with_devices(false)` is the same plugin.
    let mut other = App::new();
    other.add_plugins(InputPlugin::new(config()).with_devices(false));
    other.update();
    assert_eq!(*other.world().resource::<InputDeviceStatus>(), status);
}
