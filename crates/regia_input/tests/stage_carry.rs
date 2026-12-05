// SPDX-License-Identifier: MPL-2.0
//! A stage change keeps the gamepads (ADR-11184): a pad connected and a button held in one stage
//! are still connected and held in every later one, across 50 changes, with no second
//! `GamepadConnected` needed (the menu's controller drives the match).
//!
//! `cargo test -p regia_input --test stage_carry`

use std::time::Duration;

use regia_app::prelude::*;
use regia_app::stage::{StageHooks, change_stage, install};
use regia_input::prelude::*;
use regia_platform::{ButtonState, GamepadButton, GamepadButtonChanged, GamepadConnected};

const PAD: u64 = 7;

fn stage(_name: &str, app: &mut App) {
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f32(
        1.0 / 60.0,
    )));
    app.add_plugins(InputPlugin::new(InputConfig::new()));
}

fn held(app: &App) -> bool {
    app.world()
        .resource::<Gamepads>()
        .pad(PAD)
        .is_some_and(|pad| pad.pressed(GamepadButton::South))
}

#[test]
fn a_connected_pad_and_its_held_button_survive_fifty_stage_changes() {
    let mut app = App::new();
    install(&mut app, "menu", 0);
    stage("menu", &mut app);
    app.finish_plugins();
    app.world_mut().write_message(GamepadConnected {
        device: PAD,
        name: "Test Pad".into(),
    });
    app.update();
    app.world_mut().write_message(GamepadButtonChanged {
        device: PAD,
        button: GamepadButton::South,
        state: ButtonState::Pressed,
        value: 1.0,
    });
    app.update();
    assert!(held(&app), "the press reached the pad");
    for change in 0..50u32 {
        let next = if change.is_multiple_of(2) { "match" } else { "menu" };
        let report = change_stage(&mut app, next, &mut stage, StageHooks::default());
        assert!(
            report.carried.iter().any(|n| n.ends_with("Gamepads")),
            "the pads are carried: {:?}",
            report.carried
        );
        app.update();
        assert!(
            held(&app),
            "change {change}: the pad and its held button are kept"
        );
    }
    // The release still reaches the same pad in the last stage.
    app.world_mut().write_message(GamepadButtonChanged {
        device: PAD,
        button: GamepadButton::South,
        state: ButtonState::Released,
        value: 0.0,
    });
    app.update();
    assert!(!held(&app));
    assert!(app.world().resource::<Gamepads>().pad(PAD).is_some());
}
