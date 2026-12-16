// SPDX-License-Identifier: MPL-2.0
//! Gyro aiming through the action layer: a pad's angular velocity ([`GamepadMotion`]) read by an
//! [`InputSource::GamepadGyro`] binding, scaled by the binding's `Scale` modifier and gated by a
//! `Chord` trigger, plus the binding files that predate the gyro source.
//!
//! Value convention: x = yaw rate (positive when the pad turns right), y = pitch rate (positive
//! when the far edge tilts up), both in rad/s.

use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{Vec2, Vec3};
use regia_input::GyroSpace;
use regia_input::prelude::*;
use regia_platform::{
    ButtonState, GamepadAxisChanged, GamepadButtonChanged, GamepadConnected, GamepadDisconnected,
    GamepadMotion,
};

const DT: f32 = 1.0 / 60.0;

fn input_app(config: InputConfig) -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(DT)));
    app.add_plugins(InputPlugin::new(config));
    app
}

fn connect_pad(app: &mut App, id: u64) {
    app.world_mut().write_message(GamepadConnected {
        device: id,
        name: "Test Pad".into(),
    });
}

fn motion(app: &mut App, id: u64, yaw: f32, pitch: f32, roll: f32, up: Option<[f32; 3]>) {
    app.world_mut().write_message(GamepadMotion {
        device: id,
        yaw,
        pitch,
        roll,
        up,
    });
}

fn look(app: &App) -> Vec2 {
    app.world().resource::<Actions>().axis2d("Look")
}

fn gyro_look(space: GyroSpace, sensitivity: f32) -> InputConfig {
    InputConfig::new().action("Look", ActionKind::Axis2D).binding(
        Binding::new("Look", InputSource::GamepadGyro { space }).with_modifier(Modifier::Scale(Vec3::new(
            sensitivity,
            sensitivity,
            0.0,
        ))),
    )
}

/// Acceptance (a): one second of 1 rad/s yaw, sampled every frame, moves the bound 2D action by
/// the configured sensitivity once the per-frame value is integrated over frame time.
#[test]
fn one_second_of_unit_yaw_moves_the_look_action_by_the_sensitivity() {
    let sensitivity = 0.75;
    let mut app = input_app(gyro_look(GyroSpace::Local, sensitivity));
    connect_pad(&mut app, 7);
    app.update();
    let mut turned = Vec2::ZERO;
    for _ in 0..60 {
        motion(&mut app, 7, 1.0, 0.0, 0.0, None);
        app.update();
        turned += look(&app) * DT;
    }
    assert!(
        (turned.x - sensitivity).abs() < 1e-3,
        "1 rad/s for 1 s at sensitivity {sensitivity} turns {turned:?}"
    );
    assert!(turned.y.abs() < 1e-6, "no pitch was sampled: {turned:?}");

    motion(&mut app, 7, 0.0, 0.0, 0.0, None);
    app.update();
    assert_eq!(look(&app), Vec2::ZERO, "a still pad reads zero");
}

#[test]
fn pitch_lands_on_y_and_roll_is_not_read_in_local_space() {
    let mut app = input_app(gyro_look(GyroSpace::Local, 1.0));
    connect_pad(&mut app, 1);
    motion(&mut app, 1, 0.0, -0.5, 3.0, None);
    app.update();
    let value = look(&app);
    assert!(value.x.abs() < 1e-6 && (value.y + 0.5).abs() < 1e-6, "{value:?}");
}

#[test]
fn a_pad_without_a_gyro_reads_zero() {
    let mut app = input_app(gyro_look(GyroSpace::Local, 1.0));
    connect_pad(&mut app, 2);
    app.world_mut().write_message(GamepadAxisChanged {
        device: 2,
        axis: GamepadAxis::RightStickX,
        value: 1.0,
    });
    for _ in 0..3 {
        app.update();
        assert_eq!(look(&app), Vec2::ZERO, "sticks do not feed the gyro source");
    }
    let pads = app.world().resource::<Gamepads>();
    assert!(pads.pad(2).is_some_and(|p| p.gyro.is_none()));
}

#[test]
fn a_sample_holds_until_the_next_one_and_clears_on_disconnect() {
    let mut app = input_app(gyro_look(GyroSpace::Local, 1.0));
    connect_pad(&mut app, 3);
    motion(&mut app, 3, 2.0, 0.0, 0.0, None);
    app.update();
    app.update();
    assert!(
        (look(&app).x - 2.0).abs() < 1e-6,
        "the rate holds between samples"
    );
    app.world_mut().write_message(GamepadDisconnected { device: 3 });
    app.update();
    assert_eq!(look(&app), Vec2::ZERO, "a disconnected pad reads zero");
}

#[test]
fn samples_in_one_frame_are_averaged_and_non_finite_rates_read_zero() {
    let mut app = input_app(gyro_look(GyroSpace::Local, 1.0));
    connect_pad(&mut app, 4);
    motion(&mut app, 4, 1.0, 0.0, 0.0, None);
    motion(&mut app, 4, 3.0, 0.0, 0.0, None);
    app.update();
    assert!((look(&app).x - 2.0).abs() < 1e-6, "{:?}", look(&app));
    motion(&mut app, 4, f32::NAN, f32::INFINITY, 0.0, None);
    app.update();
    assert_eq!(look(&app), Vec2::ZERO);
}

#[test]
fn a_chord_gates_the_gyro_until_the_button_is_held() {
    let config = InputConfig::new()
        .action("Aim", ActionKind::Button)
        .action("Look", ActionKind::Axis2D)
        .binding(Binding::new(
            "Aim",
            InputSource::gamepad_button(GamepadButton::LeftTrigger),
        ))
        .binding(
            Binding::new(
                "Look",
                InputSource::GamepadGyro {
                    space: GyroSpace::Local,
                },
            )
            .with_modifier(Modifier::Scale(Vec3::new(1.0, 1.0, 0.0)))
            .with_trigger(Trigger::Chord("Aim".into())),
        );
    let mut app = input_app(config);
    connect_pad(&mut app, 5);
    motion(&mut app, 5, 1.0, 0.0, 0.0, None);
    app.update();
    app.update();
    // A Chord gates the action's phase, not its raw value: the gyro still reads, but the action
    // is not active until the chord partner is held.
    {
        let actions = app.world().resource::<Actions>();
        assert!(!actions.pressed("Look"), "no aim button, no gyro aiming");
        assert_eq!(actions.phase("Look"), ActionPhase::Idle);
    }

    app.world_mut().write_message(GamepadButtonChanged {
        device: 5,
        button: GamepadButton::LeftTrigger,
        state: ButtonState::Pressed,
        value: 1.0,
    });
    app.update();
    app.update();
    assert!(
        app.world().resource::<Actions>().pressed("Look"),
        "aim held opens the gate"
    );
    assert!((look(&app).x - 1.0).abs() < 1e-6, "aim held: {:?}", look(&app));
}

/// World space reads yaw about the gravity-up axis: a pad held upright (far edge to the sky) and
/// turned to the right rotates about its own forward axis, which local yaw does not see.
#[test]
fn world_space_yaw_follows_gravity_and_falls_back_to_local_without_it() {
    let both = InputConfig::new()
        .action("Look", ActionKind::Axis2D)
        .action("LocalLook", ActionKind::Axis2D)
        .binding(Binding::new(
            "Look",
            InputSource::GamepadGyro {
                space: GyroSpace::World,
            },
        ))
        .binding(Binding::new(
            "LocalLook",
            InputSource::GamepadGyro {
                space: GyroSpace::Local,
            },
        ));
    let mut app = input_app(both);
    connect_pad(&mut app, 6);
    // Upright pad turning right at 1 rad/s: the angular velocity is -1 about the pad's forward
    // (+y) axis, which is a roll rate of -1 in the pad's own terms.
    motion(&mut app, 6, 0.0, 0.0, -1.0, Some([0.0, 9.81, 0.0]));
    app.update();
    let world = look(&app);
    let local = app.world().resource::<Actions>().axis2d("LocalLook");
    assert!((world.x - 1.0).abs() < 1e-5, "world yaw {world:?}");
    assert!(local.x.abs() < 1e-6, "local yaw {local:?}");

    // Flat pad: world and local agree.
    motion(&mut app, 6, 0.5, 0.25, 0.0, Some([0.0, 0.0, 1.0]));
    app.update();
    let world = look(&app);
    assert!(
        (world.x - 0.5).abs() < 1e-5 && (world.y - 0.25).abs() < 1e-5,
        "{world:?}"
    );

    // No gravity reading: world falls back to local.
    motion(&mut app, 6, 0.5, 0.0, -1.0, None);
    app.update();
    assert!((look(&app).x - 0.5).abs() < 1e-5, "{:?}", look(&app));
}

#[test]
fn a_player_pad_filter_reads_only_that_pads_gyro() {
    let mut app = input_app(gyro_look(GyroSpace::Local, 1.0));
    connect_pad(&mut app, 10);
    connect_pad(&mut app, 11);
    motion(&mut app, 10, 0.2, 0.0, 0.0, None);
    motion(&mut app, 11, -0.9, 0.0, 0.0, None);
    app.update();
    assert!(
        (look(&app).x + 0.9).abs() < 1e-6,
        "the larger rate wins across pads"
    );
    let world = app.world();
    let pads = world.resource::<Gamepads>();
    let keyboard = world.resource::<Keyboard>();
    let mouse = world.resource::<Mouse>();
    let mut devices = regia_input::Devices::new(keyboard, mouse, pads);
    devices.pad = Some(10);
    let only = InputSource::GamepadGyro {
        space: GyroSpace::Local,
    }
    .raw(ActionKind::Axis2D, &devices);
    assert!((only.x - 0.2).abs() < 1e-6, "{only:?}");
}

/// Acceptance (b): binding files written before the gyro source load unchanged, and a gyro binding
/// survives a save and load.
#[test]
fn old_binding_files_load_unchanged_and_a_gyro_binding_round_trips() {
    let config_ron = r#"(
        actions: {"Jump": Button, "Move": Axis2D, "Look": Axis2D, "Fire": Button, "Throttle": Axis1D},
        contexts: {
            "Gameplay": (
                priority: 0,
                consume_lower: false,
                bindings: [
                    (action: "Jump", input: Key("Space")),
                    (action: "Move", input: Keys2D(up: "KeyW", down: "KeyS", left: "KeyA", right: "KeyD")),
                    (action: "Look", input: MouseDelta, modifiers: [Scale((0.1, 0.1, 0.0))]),
                    (action: "Fire", input: MouseButton(Left)),
                    (action: "Fire", input: GamepadButton(RightTrigger)),
                    (action: "Look", input: GamepadStick(Right)),
                    (action: "Throttle", input: GamepadAxis(LeftTrigger)),
                ],
            ),
        },
    )"#;
    let config = InputConfig::from_ron(config_ron).expect("a pre-gyro input.ron parses");
    let bindings = &config.contexts["Gameplay"].bindings;
    assert_eq!(bindings.len(), 7);
    assert_eq!(bindings[0].input, InputSource::key("Space"));
    assert_eq!(bindings[5].input, InputSource::gamepad_stick(Stick::Right));
    assert_eq!(
        bindings[6].input,
        InputSource::gamepad_axis(GamepadAxis::LeftTrigger)
    );
    let again = InputConfig::from_ron(&config.to_ron()).expect("re-parses");
    assert_eq!(again.contexts["Gameplay"].bindings, *bindings);

    let v1 = r#"(contexts: {"Gameplay": {"Jump": (action: "Jump", input: Key("KeyJ"))}})"#;
    let v2 = r#"(format_version: 2, contexts: {"Gameplay": {"Fire": (action: "Fire", input: GamepadButton(South))}})"#;
    for (text, action, input) in [
        (v1, "Jump", InputSource::key("KeyJ")),
        (v2, "Fire", InputSource::gamepad_button(GamepadButton::South)),
    ] {
        let overrides = InputOverrides::from_ron(text).expect("an older overrides file parses");
        assert_eq!(overrides.contexts["Gameplay"][action].input, input, "{text}");
        assert_eq!(overrides.format_version, regia_input::OVERRIDES_VERSION);
    }

    let gyro = gyro_look(GyroSpace::World, 2.0);
    let text = gyro.to_ron();
    assert!(text.contains("GamepadGyro"), "{text}");
    let back = InputConfig::from_ron(&text).expect("a gyro binding re-parses");
    assert_eq!(back.contexts, gyro.contexts);
    assert_eq!(
        InputSource::GamepadGyro {
            space: GyroSpace::Local
        }
        .class(),
        regia_input::DeviceClass::Gamepad
    );
}
