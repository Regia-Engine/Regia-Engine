// SPDX-License-Identifier: MPL-2.0
//! The Steam Input motion source against the mock backend: Steam's raw `GetMotionData` values
//! converted to rad/s in the gamepad motion frame, a reading every frame while a controller with a
//! motion sensor is connected, and a still pad reported once when the reading goes away (no
//! controller, bridge disabled, suspend).

use std::sync::Arc;

use regia_app::prelude::*;
use regia_ecs::ecs::message::MessageCursor;
use regia_input::{ActionKind, InputConfig, InputContext, InputContexts, InputInjection};
use regia_platform::{AppLifecycle, GamepadMotion, LifecycleEvent};
use regia_steam::input::SteamMotion;
use regia_steam::{MockSteam, STEAM_INPUT_PAD_DEVICE, SteamBackend, SteamInputSettings, SteamPlugin};

/// One raw Steam unit of angular velocity in rad/s (2000 deg/s over `SHRT_MAX`).
const RAD_PER_UNIT: f32 = 2000.0 / 32767.0 * std::f32::consts::PI / 180.0;

fn app_with(mock: &Arc<MockSteam>) -> App {
    let mut app = App::new();
    app.insert_resource(AppLifecycle::default())
        .insert_resource(
            InputConfig::new()
                .action("Look", ActionKind::Axis2D)
                .context("Gameplay", InputContext::new(0)),
        )
        .insert_resource(InputContexts::default())
        .insert_resource(InputInjection::default())
        .insert_resource(SteamInputSettings {
            enabled: true,
            player: 0,
        });
    app.world_mut()
        .resource_mut::<InputContexts>()
        .push(0, "Gameplay");
    app.add_plugins(
        SteamPlugin::from_project_settings()
            .with_backend(Arc::clone(mock) as Arc<dyn SteamBackend>)
            .with_achievements(Default::default()),
    );
    app.finish_plugins();
    app
}

fn new_motion(app: &App, cursor: &mut MessageCursor<GamepadMotion>) -> Vec<GamepadMotion> {
    cursor
        .read(app.world().resource::<Messages<GamepadMotion>>())
        .copied()
        .collect()
}

fn step(app: &mut App, cursor: &mut MessageCursor<GamepadMotion>) -> Vec<GamepadMotion> {
    app.update();
    new_motion(app, cursor)
}

fn still() -> GamepadMotion {
    SteamMotion::default().message(STEAM_INPUT_PAD_DEVICE)
}

fn turning() -> SteamMotion {
    SteamMotion {
        yaw: 1.0,
        pitch: -0.5,
        roll: 0.25,
        up: Some([0.0, 0.0, 1.0]),
    }
}

#[test]
fn raw_steam_motion_converts_to_radians_in_the_pad_frame() {
    let motion = SteamMotion::from_raw([100.0, -200.0, 300.0], [0.0, 16384.0, 16384.0])
        .expect("a reading with gravity comes from a motion sensor");
    assert!(
        (motion.pitch - 100.0 * RAD_PER_UNIT).abs() < 1e-6,
        "X is the local pitch"
    );
    assert!(
        (motion.roll - -200.0 * RAD_PER_UNIT).abs() < 1e-6,
        "Y is the local roll"
    );
    assert!(
        (motion.yaw - -300.0 * RAD_PER_UNIT).abs() < 1e-6,
        "a positive Z rate turns left, so yaw (positive right) is its negation"
    );
    assert_eq!(
        motion.up,
        Some([0.0, 16384.0, 16384.0]),
        "acceleration points at the sky"
    );

    let full = SteamMotion::from_raw([32767.0, 0.0, 0.0], [0.0, 0.0, 16384.0]).expect("sensor");
    assert!(
        (full.pitch - 2000f32.to_radians()).abs() < 1e-4,
        "full scale is 2000 deg/s"
    );

    assert_eq!(
        SteamMotion::from_raw([0.0; 3], [0.0; 3]),
        None,
        "an all-zero reading is a controller without a motion sensor"
    );
    let no_accel = SteamMotion::from_raw([10.0, 0.0, 0.0], [0.0; 3]).expect("a rate is a reading");
    assert_eq!(no_accel.up, None);
}

#[test]
fn the_bridge_reports_the_first_controllers_motion_every_frame() {
    let mock = MockSteam::shared();
    mock.set_input_controllers(1);
    mock.set_input_motion(Some(turning()));
    let mut app = app_with(&mock);
    let mut cursor = MessageCursor::default();
    let expected = turning().message(STEAM_INPUT_PAD_DEVICE);
    assert_eq!(step(&mut app, &mut cursor), vec![expected]);
    assert_eq!(
        step(&mut app, &mut cursor),
        vec![expected],
        "a steady reading is reported again"
    );

    mock.set_input_motion(None);
    assert_eq!(
        step(&mut app, &mut cursor),
        vec![still()],
        "a reading that goes away is reported once as a still pad"
    );
    assert!(step(&mut app, &mut cursor).is_empty());
}

#[test]
fn a_controller_without_a_motion_sensor_reports_nothing() {
    let mock = MockSteam::shared();
    mock.set_input_controllers(1);
    let mut app = app_with(&mock);
    let mut cursor = MessageCursor::default();
    assert!(step(&mut app, &mut cursor).is_empty());
    assert!(step(&mut app, &mut cursor).is_empty());
}

#[test]
fn unplugging_disabling_and_suspending_report_a_still_pad() {
    let mock = MockSteam::shared();
    mock.set_input_controllers(1);
    mock.set_input_motion(Some(turning()));
    let mut app = app_with(&mock);
    let mut cursor = MessageCursor::default();
    step(&mut app, &mut cursor);

    mock.set_input_controllers(0);
    assert_eq!(step(&mut app, &mut cursor), vec![still()], "unplugged");
    assert!(step(&mut app, &mut cursor).is_empty());

    mock.set_input_controllers(1);
    step(&mut app, &mut cursor);
    app.world_mut().resource_mut::<SteamInputSettings>().enabled = false;
    assert_eq!(step(&mut app, &mut cursor), vec![still()], "disabled");
    assert!(step(&mut app, &mut cursor).is_empty());

    app.world_mut().resource_mut::<SteamInputSettings>().enabled = true;
    step(&mut app, &mut cursor);
    app.world_mut().resource_mut::<AppLifecycle>().last_event = Some(LifecycleEvent::Suspended);
    app.run_lifecycle();
    app.world_mut().resource_mut::<AppLifecycle>().last_event = None;
    assert_eq!(new_motion(&app, &mut cursor), vec![still()], "suspended");
}
