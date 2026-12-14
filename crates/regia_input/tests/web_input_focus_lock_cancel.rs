// SPDX-License-Identifier: MPL-2.0
//! `web_input_focus_lock_cancel` and `web_gamepad_disconnect_and_touch`, platform-neutral halves
//! (spec 141 § 6, plan W05, ADR-11330).
//!
//! These drive the real `InputPlugin` and action evaluation with fixed steps and the same
//! [`WebInputGuard`] / [`WebGamepads`] the wasm backend feeds from the page. The browser halves
//! (real DOM pointer lock, Escape, blur, `pointercancel`, multitouch ids, injected
//! `navigator.getGamepads()` objects in Chrome/Firefox, Safari on macOS) require a browser
//! run.

use std::time::Duration;

use regia_app::prelude::*;
use regia_input::prelude::*;
use regia_input::{
    ActionKind, Binding, DeadZone, InputConfig, InputSet, InputSource, PointerLockRefusal, PointerLockState,
    RawWebGamepad, RemapSlot, Stick, TouchControlKind, TouchControls, TouchRect, TouchZone, WebActivation,
    WebGamepads, WebInputGuard, WebSignal, apply_web_input_guard, update_keyboard, update_mouse,
    update_touches,
};
use regia_platform::{
    ButtonState, GamepadAxis, GamepadButton, KeyboardInput, MouseButtonInput, MouseMotion, TouchInput,
    TouchPhase,
};

fn config() -> InputConfig {
    InputConfig::new()
        .action("Jump", ActionKind::Button)
        .action("Fire", ActionKind::Button)
        .action("Move", ActionKind::Axis2D)
        .action("Look", ActionKind::Axis2D)
        .binding(Binding::new("Look", InputSource::MouseDelta))
        .binding(Binding::new("Jump", InputSource::key("Space")))
        .binding(Binding::new(
            "Jump",
            InputSource::gamepad_button(GamepadButton::South),
        ))
        .binding(Binding::new(
            "Fire",
            InputSource::mouse_button(MouseButton::Right),
        ))
        .binding(
            Binding::new("Move", InputSource::gamepad_stick(Stick::Left))
                .with_modifier(DeadZone::radial(0.2, 1.0)),
        )
}

/// An input app with the guard installed the way the wasm plugin installs it.
fn web_app() -> App {
    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
        1.0 / 60.0,
    )));
    app.add_plugins(InputPlugin::new(config()));
    app.init_resource::<WebInputGuard>();
    app.add_systems(
        PreUpdate,
        apply_web_input_guard
            .in_set(InputSet::Devices)
            .after(update_keyboard)
            .after(update_mouse)
            .after(update_touches),
    );
    app
}

fn key(app: &mut App, name: &str, state: ButtonState) {
    app.world_mut().write_message(KeyboardInput {
        window: Entity::PLACEHOLDER,
        physical_key: name.to_string(),
        logical_key: name.to_string(),
        state,
        repeat: false,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

fn right_mouse(app: &mut App, state: ButtonState) {
    app.world_mut().write_message(MouseButtonInput {
        window: Entity::PLACEHOLDER,
        button: MouseButton::Right,
        state,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

fn touch(app: &mut App, id: u64, phase: TouchPhase) {
    touch_at(app, id, phase, (10.0, 10.0));
}

fn touch_at(app: &mut App, id: u64, phase: TouchPhase, position: (f64, f64)) {
    app.world_mut().write_message(TouchInput {
        window: Entity::PLACEHOLDER,
        id,
        phase,
        position,
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

fn motion(app: &mut App, dx: f64) {
    app.world_mut().write_message(MouseMotion {
        delta: (dx, 0.0),
        timestamp: regia_platform::InputTimestamp::ZERO,
    });
}

fn look(app: &App) -> f32 {
    app.world().resource::<Actions>().axis2d("Look").x
}

fn guard(app: &mut App) -> Mut<'_, WebInputGuard> {
    app.world_mut().resource_mut::<WebInputGuard>()
}

/// Holds Space, the right button and two fingers, then the lock is lost (Escape): nothing stays
/// held, the touches cancel, the pause UI is up and the lock is not reacquired by a click.
#[test]
fn web_input_focus_lock_cancel_lock_loss_releases_everything() {
    let mut app = web_app();
    guard(&mut app).signal(WebSignal::CanvasFocus);
    assert_eq!(
        guard(&mut app).request_pointer_lock(WebActivation::Trusted),
        Ok(())
    );
    guard(&mut app).signal(WebSignal::PointerLockAcquired);

    key(&mut app, "Space", ButtonState::Pressed);
    right_mouse(&mut app, ButtonState::Pressed);
    touch(&mut app, 7, TouchPhase::Started);
    touch(&mut app, 9, TouchPhase::Started);
    motion(&mut app, 5.0);
    app.update();
    assert!(app.world().resource::<Keyboard>().pressed("Space"));
    assert!(app.world().resource::<Mouse>().pressed(MouseButton::Right));
    assert_eq!(app.world().resource::<Touches>().count(), 2);
    assert!(look(&app) > 0.0, "locked: motion used");

    // Escape: the browser drops the lock; no key-up or pointer-up events ever arrive.
    let outcome = guard(&mut app).signal(WebSignal::PointerLockLost);
    assert!(outcome.release_held && outcome.show_pause);
    motion(&mut app, 3.0);
    app.update();
    let keyboard = app.world().resource::<Keyboard>();
    assert!(!keyboard.pressed("Space"));
    assert!(keyboard.just_released("Space"));
    let mouse = app.world().resource::<Mouse>();
    assert!(!mouse.pressed(MouseButton::Right));
    assert_eq!(look(&app), 0.0, "unlocked: relative motion dropped");
    let touches = app.world().resource::<Touches>();
    assert_eq!(touches.get(7).map(|p| p.phase), Some(TouchPhase::Cancelled));
    assert_eq!(touches.get(9).map(|p| p.phase), Some(TouchPhase::Cancelled));
    app.update();
    assert_eq!(
        app.world().resource::<Touches>().count(),
        0,
        "cancelled touches pruned"
    );
    let actions = app.world().resource::<Actions>();
    assert!(!actions.pressed("Jump") && !actions.pressed("Fire"));

    assert_eq!(guard(&mut app).pointer_lock(), PointerLockState::Paused);
    assert!(guard(&mut app).pause_ui());
    assert_eq!(
        guard(&mut app).request_pointer_lock(WebActivation::Trusted),
        Err(PointerLockRefusal::PausedNeedsResume),
        "Escape never leads to an immediate reacquire"
    );
    motion(&mut app, 4.0);
    app.update();
    assert_eq!(look(&app), 0.0, "paused: still no relative motion");
    assert_eq!(guard(&mut app).resume_from_pause(WebActivation::Trusted), Ok(()));
    guard(&mut app).signal(WebSignal::PointerLockAcquired);
    motion(&mut app, 2.0);
    app.update();
    assert!(look(&app) > 0.0, "relocked from the pause UI");
}

/// A hidden page (tab switch, freeze) releases held input once; showing it again does not.
#[test]
fn web_input_focus_lock_cancel_hidden_page_releases_once() {
    let mut app = web_app();
    guard(&mut app).signal(WebSignal::CanvasFocus);
    key(&mut app, "KeyW", ButtonState::Pressed);
    app.update();
    assert!(app.world().resource::<Keyboard>().pressed("KeyW"));
    guard(&mut app).signal(WebSignal::PageHidden);
    guard(&mut app).signal(WebSignal::PageHidden);
    app.update();
    assert!(!app.world().resource::<Keyboard>().pressed("KeyW"));
    guard(&mut app).signal(WebSignal::PageVisible);
    key(&mut app, "KeyW", ButtonState::Pressed);
    app.update();
    assert!(
        app.world().resource::<Keyboard>().pressed("KeyW"),
        "new presses work after show"
    );
    assert_eq!(guard(&mut app).status(Vec::new()).releases, 1);
}

fn standard(buttons: &[(usize, f32)], axes: [f32; 4]) -> RawWebGamepad {
    let mut b = vec![0.0; 17];
    for &(i, v) in buttons {
        b[i] = v;
    }
    RawWebGamepad {
        index: 0,
        id: "Xbox Wireless Controller (STANDARD GAMEPAD)".into(),
        mapping: "standard".into(),
        connected: true,
        buttons: b,
        axes: axes.to_vec(),
    }
}

fn odd_pad(buttons: Vec<f32>, axes: Vec<f32>) -> RawWebGamepad {
    RawWebGamepad {
        index: 1,
        id: "0079-0006-Generic USB Joystick".into(),
        mapping: String::new(),
        connected: true,
        buttons,
        axes,
    }
}

fn feed(app: &mut App, pads: &mut WebGamepads, raw: &[RawWebGamepad], active: bool) {
    let messages = pads.update(raw, active);
    let world = app.world_mut();
    for message in messages.connected {
        world.write_message(message);
    }
    for message in messages.disconnected {
        world.write_message(message);
    }
    for message in messages.buttons {
        world.write_message(message);
    }
    for message in messages.axes {
        world.write_message(message);
    }
    app.update();
}

/// Standard mapping drives actions, the stick dead zone holds a small deflection at zero, an
/// inactive (hidden) page reads neutral values with the same id, and disconnect releases.
#[test]
fn web_gamepad_disconnect_and_touch_standard_mapping_dead_zone_and_disconnect() {
    let mut app = web_app();
    let mut pads = WebGamepads::default();
    // Inside the 0.2 radial dead zone; Gamepad API Y down-positive.
    feed(
        &mut app,
        &mut pads,
        &[standard(&[(0, 1.0)], [0.1, -0.1, 0.0, 0.0])],
        true,
    );
    let id = pads.device_id(&standard(&[], [0.0; 4]));
    assert!(id.is_some());
    let actions = app.world().resource::<Actions>();
    assert!(actions.pressed("Jump"), "standard button 0 is South");
    assert_eq!(actions.axis2d("Move"), regia_core::math::Vec2::ZERO, "dead zone");

    feed(
        &mut app,
        &mut pads,
        &[standard(&[(0, 1.0)], [0.0, -1.0, 0.0, 0.0])],
        true,
    );
    let up = app.world().resource::<Actions>().axis2d("Move");
    assert!(up.y > 0.9, "stick up (Gamepad API -1) is up-positive: {up}");

    // Hidden page: still connected, same id, neutral.
    feed(
        &mut app,
        &mut pads,
        &[standard(&[(0, 1.0)], [0.0, -1.0, 0.0, 0.0])],
        false,
    );
    assert_eq!(
        pads.device_id(&standard(&[], [0.0; 4])),
        id,
        "id kept while hidden"
    );
    let actions = app.world().resource::<Actions>();
    assert!(!actions.pressed("Jump"), "nothing held while hidden");
    assert_eq!(actions.axis2d("Move"), regia_core::math::Vec2::ZERO);

    feed(&mut app, &mut pads, &[standard(&[(0, 1.0)], [0.0; 4])], true);
    assert!(app.world().resource::<Actions>().pressed("Jump"));
    feed(&mut app, &mut pads, &[], true);
    assert_eq!(pads.connected(), 0);
    assert!(
        !app.world().resource::<Actions>().pressed("Jump"),
        "disconnect releases"
    );
}

/// An unknown layout connects without input and is listed for the remap UI; a captured remap
/// makes its raw button and axis drive the same actions.
#[test]
fn web_gamepad_disconnect_and_touch_unknown_layout_needs_and_accepts_a_remap() {
    let mut app = web_app();
    let mut pads = WebGamepads::default();
    let rest = odd_pad(vec![0.0; 12], vec![0.0; 4]);
    let pressed3 = odd_pad(
        {
            let mut b = vec![0.0; 12];
            b[3] = 1.0;
            b
        },
        vec![0.0; 4],
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&pressed3), true);
    assert_eq!(pads.unknown_layouts(), vec![rest.id.clone()], "remap UI needed");
    assert!(
        !app.world().resource::<Actions>().pressed("Jump"),
        "no input before a remap"
    );

    pads.start_remap(rest.id.clone(), RemapSlot::Button(GamepadButton::South));
    feed(&mut app, &mut pads, std::slice::from_ref(&rest), true); // the capture's rest frame
    feed(&mut app, &mut pads, std::slice::from_ref(&pressed3), true); // the player presses raw 3
    assert!(pads.remap_in_progress().is_none());
    assert!(pads.unknown_layouts().is_empty());
    feed(&mut app, &mut pads, std::slice::from_ref(&pressed3), true);
    assert!(
        app.world().resource::<Actions>().pressed("Jump"),
        "raw 3 now drives South"
    );

    pads.start_remap(rest.id.clone(), RemapSlot::Axis(GamepadAxis::LeftStickY));
    feed(&mut app, &mut pads, std::slice::from_ref(&rest), true);
    let pushed_up = odd_pad(vec![0.0; 12], vec![0.0, -1.0, 0.0, 0.0]);
    feed(&mut app, &mut pads, std::slice::from_ref(&pushed_up), true);
    let remap = pads.remap(&rest.id).cloned().unwrap_or_default();
    assert_eq!(
        remap.axes.get(&1),
        Some(&(GamepadAxis::LeftStickY, true)),
        "inverted capture"
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&pushed_up), true);
    assert!(app.world().resource::<Actions>().axis2d("Move").y > 0.9);
}

/// Cross-type remap capture (ADR-11678): remembers which side was captured.
/// An axis moved past 0.6 for a button slot drives that button (including negative travel with
/// inversion); a button pressed past 0.5 for an axis slot drives that axis; reassigning a slot
/// across types retires the previous binding.
#[test]
fn web_gamepad_remap_cross_type_axis_drives_button_and_button_drives_axis() {
    let mut app = web_app();
    let mut pads = WebGamepads::default();
    let rest = odd_pad(vec![0.0; 12], vec![0.0; 4]);

    // 1. Axis moved positive past 0.6 assigned to a button slot (South -> Jump).
    //    All raw buttons stay 0.0, so reading `pad.buttons[2]` can never press Jump.
    pads.start_remap(rest.id.clone(), RemapSlot::Button(GamepadButton::South));
    feed(&mut app, &mut pads, std::slice::from_ref(&rest), true);
    let axis2_pos = odd_pad(vec![0.0; 12], vec![0.0, 0.0, 0.85, 0.0]);
    feed(&mut app, &mut pads, std::slice::from_ref(&axis2_pos), true);
    assert!(pads.remap_in_progress().is_none(), "axis capture finished");
    assert!(
        pads.unknown_layouts().is_empty(),
        "cross-type remap makes layout usable"
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&axis2_pos), true);
    assert!(
        app.world().resource::<Actions>().pressed("Jump"),
        "positive axis 2 must press South"
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&rest), true);
    assert!(
        !app.world().resource::<Actions>().pressed("Jump"),
        "axis 2 at rest releases South"
    );
    let axis2_neg = odd_pad(vec![0.0; 12], vec![0.0, 0.0, -0.85, 0.0]);
    feed(&mut app, &mut pads, std::slice::from_ref(&axis2_neg), true);
    assert!(
        !app.world().resource::<Actions>().pressed("Jump"),
        "opposite axis direction must not press South"
    );

    // 2. Axis moved negative past 0.6 assigned to a button slot (inverted axis -> button).
    pads.start_remap(rest.id.clone(), RemapSlot::Button(GamepadButton::South));
    feed(&mut app, &mut pads, std::slice::from_ref(&rest), true);
    feed(&mut app, &mut pads, std::slice::from_ref(&axis2_neg), true);
    feed(&mut app, &mut pads, std::slice::from_ref(&axis2_neg), true);
    assert!(
        app.world().resource::<Actions>().pressed("Jump"),
        "negative axis 2 must press South when captured inverted"
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&axis2_pos), true);
    assert!(
        !app.world().resource::<Actions>().pressed("Jump"),
        "positive axis 2 must not press inverted South"
    );

    // 3. Button pressed past 0.5 assigned to an axis slot (LeftStickY -> Move.y).
    //    Button index 5 is past axes.len() (4) and all raw axes stay 0.0, so reading `pad.axes[5]`
    //    can never move the stick.
    pads.start_remap(rest.id.clone(), RemapSlot::Axis(GamepadAxis::LeftStickY));
    feed(&mut app, &mut pads, std::slice::from_ref(&rest), true);
    let button5 = odd_pad(
        {
            let mut b = vec![0.0; 12];
            b[5] = 1.0;
            b
        },
        vec![0.0; 4],
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&button5), true);
    assert!(pads.remap_in_progress().is_none(), "button capture finished");
    feed(&mut app, &mut pads, std::slice::from_ref(&button5), true);
    assert!(
        app.world().resource::<Actions>().axis2d("Move").y > 0.9,
        "button 5 must drive LeftStickY"
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&rest), true);
    assert_eq!(
        app.world().resource::<Actions>().axis2d("Move").y,
        0.0,
        "released button 5 returns LeftStickY to 0"
    );

    // 4. Reassigning South back to a raw button retires the previous axis-to-button binding.
    pads.start_remap(rest.id.clone(), RemapSlot::Button(GamepadButton::South));
    feed(&mut app, &mut pads, std::slice::from_ref(&rest), true);
    let button3 = odd_pad(
        {
            let mut b = vec![0.0; 12];
            b[3] = 1.0;
            b
        },
        vec![0.0; 4],
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&button3), true);
    feed(&mut app, &mut pads, std::slice::from_ref(&button3), true);
    assert!(
        app.world().resource::<Actions>().pressed("Jump"),
        "reassigned button 3 drives South without being overwritten by stale axis binding"
    );
    feed(&mut app, &mut pads, std::slice::from_ref(&axis2_neg), true);
    assert!(
        !app.world().resource::<Actions>().pressed("Jump"),
        "retired axis 2 binding no longer drives South"
    );
}

/// Two fingers (distinct ids) drive a virtual stick and a virtual button through the same action
/// map as native; a hidden page (no finger-up events ever arrive) cancels both, and fresh touches
/// work again once the page is visible.
#[test]
fn web_gamepad_disconnect_and_touch_virtual_controls_cancel_on_hidden() {
    let mut app = web_app();
    app.world_mut().spawn((
        regia_platform::Window {
            physical_size: (1000, 500),
            ..Default::default()
        },
        regia_platform::PrimaryWindow,
    ));
    let mut controls = TouchControls::default();
    controls.zones = vec![
        TouchZone {
            name: "move".into(),
            rect: TouchRect::left_half(),
            action: "Move".into(),
            kind: TouchControlKind::Stick {
                radius_px: 100.0,
                dead_zone: 0.0,
            },
        },
        TouchZone {
            name: "fire".into(),
            rect: TouchRect::right_half(),
            action: "Fire".into(),
            kind: TouchControlKind::Button,
        },
    ];
    app.insert_resource(controls);
    guard(&mut app).signal(WebSignal::CanvasFocus);

    touch_at(&mut app, 101, TouchPhase::Started, (100.0, 100.0));
    touch_at(&mut app, 202, TouchPhase::Started, (800.0, 100.0));
    app.update();
    touch_at(&mut app, 101, TouchPhase::Moved, (150.0, 100.0));
    app.update();
    let actions = app.world().resource::<Actions>();
    assert!(actions.pressed("Fire"), "virtual button");
    assert_eq!(actions.axis2d("Move").x, 0.5, "virtual stick");

    guard(&mut app).signal(WebSignal::PageHidden);
    app.update();
    app.update();
    assert_eq!(app.world().resource::<Touches>().count(), 0);
    let actions = app.world().resource::<Actions>();
    assert!(
        !actions.pressed("Fire") && !actions.pressed("Move"),
        "hidden page cancels touches"
    );

    guard(&mut app).signal(WebSignal::PageVisible);
    touch_at(&mut app, 303, TouchPhase::Started, (800.0, 100.0));
    app.update();
    assert!(
        app.world().resource::<Actions>().pressed("Fire"),
        "a new finger works after show"
    );
}
