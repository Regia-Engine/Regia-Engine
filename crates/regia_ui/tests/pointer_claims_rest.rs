// SPDX-License-Identifier: MPL-2.0
//! Pointer claims beyond mouse buttons (ADR-10680, KI-AU-001; extends ADR-7976): a UI drag's
//! motion, the wheel over a widget, and a finger that lands on a widget belong to the UI, so
//! gameplay bindings (mouse motion), touch zones and gesture bindings, and systems that read the
//! devices through `regia_input::GameMouse` / `GameTouches` never see them. Each case has its
//! control: the same input off the widget still reaches the game. Driven through the real
//! `UiPlugin` and `InputPlugin` with platform messages, as a window delivers them. Headless: no
//! window surface, no GPU, 60 Hz frames on the default 60 Hz fixed step.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use regia_app::TimeUpdateStrategy;
use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_input::{
    GameMouse, GameTouches, GestureBinding, GestureKind, PointerClaims, TouchControlKind, TouchControls,
    TouchRect, TouchZone, Touches,
};
use regia_platform::{ButtonState, MouseButton, TouchPhase};
use regia_ui::prelude::*;

/// What a gameplay system read through `GameMouse` / `GameTouches` this frame.
#[derive(Resource, Debug, Default, Clone, PartialEq)]
struct GameRead {
    left_pressed: bool,
    delta: [f32; 2],
    wheel: [f32; 2],
    fingers: Vec<u64>,
}

fn read_game_devices(
    mouse: Res<regia_input::Mouse>,
    touches: Res<Touches>,
    claims: Option<Res<PointerClaims>>,
    mut read: ResMut<GameRead>,
) {
    let game = GameMouse::new(&mouse, claims.as_deref());
    let fingers = GameTouches::new(&touches, claims.as_deref());
    *read = GameRead {
        left_pressed: game.pressed(MouseButton::Left),
        delta: game.delta().to_array(),
        wheel: game.wheel().to_array(),
        fingers: fingers.iter().map(|p| p.id).collect(),
    };
}

fn app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
        1.0 / 60.0,
    )));
    app.add_plugins(UiPlugin::code_only());
    app.add_message::<regia_platform::WindowResized>()
        .add_message::<regia_platform::WindowScaleFactorChanged>()
        .add_message::<regia_platform::ImeEvent>();
    app.add_plugins(InputPlugin::new(
        InputConfig::new()
            .action("Look", ActionKind::Axis2D)
            .action("Fire", ActionKind::Button)
            .action("Tapped", ActionKind::Button)
            .binding(Binding::new("Look", InputSource::MouseDelta)),
    ));
    app.world_mut().spawn((
        regia_platform::Window {
            physical_size: (1000, 500),
            ..Default::default()
        },
        regia_platform::PrimaryWindow,
    ));
    let mut controls = TouchControls::default();
    controls.zones = vec![TouchZone {
        name: "fire".into(),
        rect: TouchRect::right_half(),
        action: "Fire".into(),
        kind: TouchControlKind::Button,
    }];
    controls.gestures = vec![GestureBinding {
        gesture: GestureKind::Tap,
        action: "Tapped".into(),
        rect: None,
        frames: 1,
    }];
    app.insert_resource(controls);
    app.init_resource::<GameRead>();
    // Read where gameplay reads raw devices: after the devices and the UI's claims, before the
    // evaluation (the fixed-step chain clears the frame's mouse motion before `Update`).
    app.add_systems(
        PreUpdate,
        read_game_devices
            .after(regia_ui::interaction::claim_pointer_buttons)
            .before(regia_input::InputSet::Evaluation),
    );
    app.update();
    app
}

/// A clickable widget at window px `rect` (laid out by hand: no layout pass needed).
fn widget(app: &mut App, rect: [f32; 4]) -> Entity {
    app.world_mut()
        .spawn((
            Interactable::default(),
            ComputedNode {
                rect,
                clip_rect: rect,
                scale: 1.0,
                ..Default::default()
            },
        ))
        .id()
}

fn cursor(app: &mut App, x: f64, y: f64) {
    app.world_mut().write_message(regia_platform::CursorMoved {
        window: Entity::PLACEHOLDER,
        position: (x, y),
        timestamp: Default::default(),
    });
}

fn button(app: &mut App, button: MouseButton, state: ButtonState) {
    app.world_mut().write_message(regia_platform::MouseButtonInput {
        window: Entity::PLACEHOLDER,
        button,
        state,
        timestamp: Default::default(),
    });
}

fn motion(app: &mut App, dx: f64, dy: f64) {
    app.world_mut().write_message(regia_platform::MouseMotion {
        delta: (dx, dy),
        timestamp: Default::default(),
    });
}

fn wheel(app: &mut App, dy: f32) {
    app.world_mut().write_message(regia_platform::MouseWheel {
        window: Entity::PLACEHOLDER,
        delta: (0.0, dy),
        unit: regia_platform::WheelUnit::Line,
        timestamp: Default::default(),
    });
}

fn touch(app: &mut App, id: u64, phase: TouchPhase, at: (f64, f64)) {
    app.world_mut().write_message(regia_platform::TouchInput {
        window: Entity::PLACEHOLDER,
        id,
        phase,
        position: at,
        timestamp: Default::default(),
    });
}

fn look(app: &App) -> regia_core::math::Vec2 {
    app.world().resource::<Actions>().axis2d("Look")
}

fn read(app: &App) -> GameRead {
    app.world().resource::<GameRead>().clone()
}

/// A drag that starts on a widget (a slider, a list) moves the mouse, but the `MouseDelta` look
/// binding and `GameMouse::delta` read zero until the button is up; then motion is the game's
/// again. Control: the same drag started on the world turns the look.
#[test]
fn a_drag_that_starts_on_a_widget_does_not_turn_the_look() {
    let mut app = app();
    widget(&mut app, [0.0, 0.0, 100.0, 100.0]);
    cursor(&mut app, 50.0, 50.0);
    app.update();
    button(&mut app, MouseButton::Left, ButtonState::Pressed);
    app.update();
    for frame in 0..4 {
        motion(&mut app, 12.0, -5.0);
        app.update();
        assert_eq!(
            look(&app),
            regia_core::math::Vec2::ZERO,
            "a UI drag turned the look (frame {frame})"
        );
        let game = read(&app);
        assert_eq!(game.delta, [0.0, 0.0], "GameMouse saw a UI drag's motion");
        assert!(!game.left_pressed, "GameMouse saw the UI's press");
    }
    button(&mut app, MouseButton::Left, ButtonState::Released);
    app.update();
    app.update();
    motion(&mut app, 12.0, -5.0);
    app.update();
    assert_ne!(
        look(&app),
        regia_core::math::Vec2::ZERO,
        "motion after the release is the game's"
    );
    assert_eq!(read(&app).delta, [12.0, -5.0]);

    // Control: a world drag.
    let mut app = self::app();
    widget(&mut app, [0.0, 0.0, 100.0, 100.0]);
    cursor(&mut app, 300.0, 300.0);
    app.update();
    button(&mut app, MouseButton::Left, ButtonState::Pressed);
    app.update();
    motion(&mut app, 12.0, -5.0);
    app.update();
    assert_ne!(
        look(&app),
        regia_core::math::Vec2::ZERO,
        "a world drag turns the look"
    );
    let game = read(&app);
    assert_eq!(game.delta, [12.0, -5.0]);
    assert!(game.left_pressed);
}

/// The wheel over a widget is the UI's for that frame (`GameMouse::wheel` is zero); over the world
/// it is the game's, and the claim does not outlive the frame the wheel moved in.
#[test]
fn the_wheel_over_a_widget_is_the_uis() {
    let mut app = app();
    widget(&mut app, [0.0, 0.0, 100.0, 100.0]);
    cursor(&mut app, 50.0, 50.0);
    app.update();
    wheel(&mut app, 2.0);
    app.update();
    assert!(app.world().resource::<PointerClaims>().wheel_claimed());
    assert_eq!(
        read(&app).wheel,
        [0.0, 0.0],
        "GameMouse saw the wheel over a widget"
    );
    app.update();
    assert!(!app.world().resource::<PointerClaims>().wheel_claimed());

    cursor(&mut app, 300.0, 300.0);
    app.update();
    wheel(&mut app, 2.0);
    app.update();
    assert!(!app.world().resource::<PointerClaims>().wheel_claimed());
    assert_ne!(
        read(&app).wheel,
        [0.0, 0.0],
        "the wheel over the world is the game's"
    );
}

/// A finger that lands on a widget is the UI's until it lifts: the touch zone under it holds
/// nothing, its tap pulses no gesture binding, and `GameTouches` does not list it. A finger that
/// lands on the world still drives the zone and the tap binding, even while the claimed one is
/// down.
#[test]
fn a_finger_on_a_widget_reaches_no_touch_zone_or_gesture() {
    let mut app = app();
    // One widget over the right-half fire zone, one over the free left half.
    widget(&mut app, [600.0, 0.0, 100.0, 100.0]);
    widget(&mut app, [0.0, 0.0, 100.0, 100.0]);

    touch(&mut app, 7, TouchPhase::Started, (650.0, 50.0));
    app.update();
    assert!(
        !app.world().resource::<Actions>().pressed("Fire"),
        "a finger on a widget held the zone under it"
    );
    assert_eq!(app.world().resource::<PointerClaims>().claimed_touches(), &[7]);
    assert!(
        read(&app).fingers.is_empty(),
        "GameTouches listed the UI's finger"
    );

    // A world finger in the same zone while the claimed one is down: the zone is the game's.
    touch(&mut app, 8, TouchPhase::Started, (800.0, 300.0));
    app.update();
    assert!(
        app.world().resource::<Actions>().pressed("Fire"),
        "a world finger drives the zone"
    );
    assert_eq!(read(&app).fingers, vec![8]);
    touch(&mut app, 8, TouchPhase::Ended, (800.0, 300.0));
    touch(&mut app, 7, TouchPhase::Ended, (650.0, 50.0));
    app.update();
    app.update();
    assert!(
        app.world()
            .resource::<PointerClaims>()
            .claimed_touches()
            .is_empty()
    );

    // A tap on the left widget pulses nothing; a tap on the free left half pulses the binding.
    touch(&mut app, 9, TouchPhase::Started, (50.0, 50.0));
    app.update();
    touch(&mut app, 9, TouchPhase::Ended, (50.0, 50.0));
    app.update();
    assert!(
        !app.world()
            .resource::<Actions>()
            .just_pressed_this_frame("Tapped"),
        "a tap on a widget pulsed a gesture binding"
    );
    app.update();
    assert!(!app.world().resource::<Actions>().pressed("Tapped"));
    touch(&mut app, 10, TouchPhase::Started, (300.0, 300.0));
    app.update();
    touch(&mut app, 10, TouchPhase::Ended, (300.0, 300.0));
    app.update();
    assert!(
        app.world().resource::<Actions>().pressed("Tapped"),
        "a tap on the world pulses the binding"
    );
}

/// A finger id the platform reuses after a lift is decided afresh: the first touch landed on the
/// world, the next one with the same id lands on a widget and is claimed.
#[test]
fn a_reused_finger_id_is_decided_again() {
    let mut app = app();
    widget(&mut app, [600.0, 0.0, 100.0, 100.0]);
    touch(&mut app, 0, TouchPhase::Started, (800.0, 300.0));
    app.update();
    assert!(app.world().resource::<Actions>().pressed("Fire"));
    touch(&mut app, 0, TouchPhase::Ended, (800.0, 300.0));
    app.update();
    app.update();
    touch(&mut app, 0, TouchPhase::Started, (650.0, 50.0));
    app.update();
    assert_eq!(app.world().resource::<PointerClaims>().claimed_touches(), &[0]);
    assert!(!app.world().resource::<Actions>().pressed("Fire"));
}
