// SPDX-License-Identifier: MPL-2.0
//! Playable drone framework tests (`regia_framework::drone`, ADR-15927):
//! - Stabilized first-person gimbal camera keeps the horizon level during aggressive pitch and roll.
//! - Third-person chase camera toggle shows the visual drone model (`Visibility::Visible` /
//!   `InheritedVisibility(true)`) and first-person hides it (`Visibility::Hidden` /
//!   `InheritedVisibility(false)`).
//! - Keyboard/mouse and gamepad input bindings drive flight controls, boost, flip-and-burn,
//!   flight-mode toggle and camera view toggle.
//! - End-to-end `DronePlugin` ECS schedule drives physics, telemetry, cameras and spinning rotor
//!   visuals cleanly.

use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3, det_quat_from_yaw_pitch_roll, det_yaw_pitch_roll};
use regia_framework::drone::{
    BOOST_ACTION, CAMERA_TOGGLE_ACTION, CYCLIC_ACTION, DroneBindings, DroneCameraController, DroneGimbal,
    DronePlugin, DroneRotorVisual, DroneViewMode, DroneVisualModel, FLIP_BURN_ACTION, LOOK_ACTION,
    MODE_TOGGLE_ACTION, THROTTLE_YAW_ACTION, drone_input_config,
};
use regia_input::{InputInjection, InputPlugin};
use regia_physics::PhysicsPlugin;
use regia_physics::multirotor::{
    FlightMode, FlightPhase, MultirotorCommand, MultirotorConfig, MultirotorTelemetry, spawn_multirotor,
};
use regia_scene::components::{InheritedVisibility, Visibility};
use regia_scene::{ScenePlugin, Transform};

fn fixed_step_app() -> App {
    let mut app = App::new();
    app.add_plugins((
        MinimalPlugins,
        ScenePlugin,
        InputPlugin::new(drone_input_config()),
        PhysicsPlugin,
        DronePlugin,
    ));
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app
}

#[test]
fn first_person_gimbal_stabilizes_horizon_during_pitch_and_roll() {
    let mut gimbal = DroneGimbal {
        pitch_rad: -0.15,
        follow_speed: 0.0, // instant snap for deterministic angle check
        ..DroneGimbal::default()
    };
    // Tilt the drone strongly: +35 deg pitch, -40 deg roll, +60 deg yaw.
    let drone_rot = det_quat_from_yaw_pitch_roll(
        -60.0_f32.to_radians(),
        35.0_f32.to_radians(),
        -40.0_f32.to_radians(),
    );
    let drone_pos = Vec3::new(10.0, 50.0, -25.0);
    let (cam_pos, cam_rot) = gimbal.step_pose(drone_pos, drone_rot, FlightPhase::Normal, 1.0 / 60.0);

    // Mount offset transforms with drone body.
    let expected_pos = drone_pos + drone_rot * gimbal.mount_offset;
    assert!((cam_pos - expected_pos).length() < 1.0e-5);

    // Horizon stays level (roll ~ 0) and gimbal holds its commanded pitch (-0.15 rad).
    let (_, pitch, roll) = det_yaw_pitch_roll(cam_rot);
    assert!(
        roll.abs() < 1.0e-3,
        "gimbal failed to stabilize roll: {roll:.4} rad"
    );
    assert!(
        (pitch - (-0.15)).abs() < 1.0e-3,
        "gimbal pitch drifted from -0.15: {pitch:.4} rad"
    );
}

#[test]
fn third_person_toggle_shows_drone_model_and_first_person_hides_it() {
    let mut app = fixed_step_app();
    let drone = spawn_multirotor(
        app.world_mut(),
        MultirotorConfig::quad_x(),
        Vec3::new(0.0, 40.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn drone");
    app.world_mut().entity_mut(drone).insert(DroneBindings::default());

    let model = app
        .world_mut()
        .spawn((
            Transform::default(),
            Visibility::Hidden,
            ChildOf(drone),
            DroneVisualModel { drone },
        ))
        .id();
    let rotor_vis = app
        .world_mut()
        .spawn((
            Transform::default(),
            Visibility::Inherited,
            ChildOf(model),
            DroneRotorVisual {
                drone,
                rotor_index: 0,
                angle_rad: 0.0,
            },
        ))
        .id();
    let camera = app
        .world_mut()
        .spawn((
            Transform::default(),
            DroneCameraController::new(drone, DroneViewMode::FirstPersonGimbal),
        ))
        .id();

    // First-person gimbal: model hidden, camera near nose mount.
    app.update();
    assert_eq!(app.world().get::<Visibility>(model), Some(&Visibility::Hidden));
    assert_eq!(
        app.world().get::<InheritedVisibility>(model),
        Some(&InheritedVisibility(false))
    );
    assert_eq!(
        app.world().get::<InheritedVisibility>(rotor_vis),
        Some(&InheritedVisibility(false))
    );
    let fp_pos = app.world().get::<Transform>(camera).expect("cam").translation;
    let drone_pos = app.world().get::<Transform>(drone).expect("drone").translation;
    assert!(
        (fp_pos - drone_pos).length() < 0.5,
        "first-person camera should sit at nose gimbal: dist={}",
        (fp_pos - drone_pos).length()
    );

    // Toggle to third-person chase via the input action (`drone_camera_toggle` -> V / Gamepad West).
    app.world_mut()
        .resource_mut::<InputInjection>()
        .hold(CAMERA_TOGGLE_ACTION, Vec3::X);
    app.update();
    app.world_mut()
        .resource_mut::<InputInjection>()
        .release(CAMERA_TOGGLE_ACTION);
    app.update();

    let cam_ctrl = app
        .world()
        .get::<DroneCameraController>(camera)
        .expect("cam ctrl");
    assert_eq!(cam_ctrl.view_mode, DroneViewMode::ThirdPersonChase);
    assert_eq!(app.world().get::<Visibility>(model), Some(&Visibility::Visible));
    assert_eq!(
        app.world().get::<InheritedVisibility>(model),
        Some(&InheritedVisibility(true))
    );
    assert_eq!(
        app.world().get::<InheritedVisibility>(rotor_vis),
        Some(&InheritedVisibility(true))
    );

    let tp_pos = app.world().get::<Transform>(camera).expect("cam").translation;
    let drone_pos2 = app.world().get::<Transform>(drone).expect("drone").translation;
    let sep = (tp_pos - drone_pos2).length();
    assert!(
        sep > 2.0 && sep < 6.0,
        "third-person chase camera should sit behind drone: sep={sep:.2}"
    );

    // Visual rotor should have spun under live hover RPM.
    let rv = app.world().get::<DroneRotorVisual>(rotor_vis).expect("rotor vis");
    assert!(rv.angle_rad > 0.0, "rotor visual did not spin");
}

#[test]
fn gamepad_and_keyboard_mouse_bindings_drive_drone_and_modes() {
    let config = drone_input_config();
    let gameplay = config.gameplay();
    // Verify both keyboard/mouse AND gamepad bindings exist in the default input config.
    let has_keyboard = gameplay
        .iter()
        .any(|b| b.action == CYCLIC_ACTION && matches!(b.input, regia_input::InputSource::Keys2D { .. }));
    let has_gamepad_stick = gameplay
        .iter()
        .any(|b| b.action == CYCLIC_ACTION && matches!(b.input, regia_input::InputSource::GamepadStick(_)));
    let has_mouse = gameplay
        .iter()
        .any(|b| b.action == LOOK_ACTION && matches!(b.input, regia_input::InputSource::MouseDelta));
    let has_gamepad_boost = gameplay
        .iter()
        .any(|b| b.action == BOOST_ACTION && matches!(b.input, regia_input::InputSource::GamepadButton(_)));
    assert!(has_keyboard, "missing keyboard cyclic binding");
    assert!(has_gamepad_stick, "missing gamepad stick cyclic binding");
    assert!(has_mouse, "missing mouse look binding");
    assert!(has_gamepad_boost, "missing gamepad boost trigger binding");

    // Verify injected actions drive pitch, roll, yaw, climb, boost, mode toggle and flip-and-burn.
    let mut app = fixed_step_app();
    let drone = spawn_multirotor(
        app.world_mut(),
        MultirotorConfig::quad_x(),
        Vec3::new(0.0, 60.0, 0.0),
        Quat::IDENTITY,
        Vec3::ZERO,
    )
    .expect("spawn");
    app.world_mut().entity_mut(drone).insert(DroneBindings::default());

    {
        let mut inj = app.world_mut().resource_mut::<InputInjection>();
        inj.hold(CYCLIC_ACTION, Vec3::new(0.5, 0.8, 0.0));
        inj.hold(THROTTLE_YAW_ACTION, Vec3::new(0.4, 0.6, 0.0));
        inj.hold(BOOST_ACTION, Vec3::new(0.9, 0.0, 0.0));
    }
    app.update();
    let cmd = *app.world().get::<MultirotorCommand>(drone).expect("cmd");
    assert!((cmd.roll - 0.5).abs() < 1.0e-4);
    assert!((cmd.pitch - (-0.8)).abs() < 1.0e-4, "forward pitches nose down");
    assert!((cmd.yaw - 0.4).abs() < 1.0e-4);
    assert!((cmd.climb - 0.6).abs() < 1.0e-4);
    assert!((cmd.boost - 0.9).abs() < 1.0e-4);

    // Toggle mode to Acro.
    app.world_mut()
        .resource_mut::<InputInjection>()
        .hold(MODE_TOGGLE_ACTION, Vec3::X);
    app.update();
    assert_eq!(
        app.world().get::<MultirotorCommand>(drone).expect("cmd").mode,
        FlightMode::Acro
    );

    // Trigger flip-and-burn.
    app.world_mut()
        .resource_mut::<InputInjection>()
        .hold(FLIP_BURN_ACTION, Vec3::X);
    app.update();
    let telemetry = app.world().get::<MultirotorTelemetry>(drone).expect("telemetry");
    assert_eq!(telemetry.phase, FlightPhase::FlipPitching);
}
