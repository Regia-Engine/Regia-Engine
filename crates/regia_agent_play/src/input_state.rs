// SPDX-License-Identifier: MPL-2.0
//! `input.state`: the keys [`regia_input::Keyboard`] is reporting, including a key held across
//! focus gain (ADR-14498).

use regia_ecs::prelude::World;
use regia_input::Keyboard;
use serde_json::{Value, json};

use crate::protocol::{RpcError, UNSUPPORTED};

/// Longest physical key name `keys` accepts, in bytes.
const MAX_KEY_BYTES: usize = 64;

/// `input.state {keys?}`: held, edge and held-across-focus flags, plus desktop gamepad opens.
#[doc(hidden)]
pub fn state(world: &World, params: &Value) -> Result<Value, RpcError> {
    let requested = key_filter(params)?;
    let Some(keyboard) = world.get_resource::<Keyboard>() else {
        return Err(RpcError::new(
            UNSUPPORTED,
            "input_not_installed",
            "no Keyboard in this app",
            "add regia_input::InputPlugin",
        ));
    };
    let names = match requested {
        Some(names) => names,
        None => keyboard.reported_keys(),
    };
    let keys: Vec<Value> = names
        .iter()
        .map(|name| {
            json!({
                "key": name,
                "pressed": keyboard.pressed(name),
                "just_pressed": keyboard.just_pressed(name),
                "just_released": keyboard.just_released(name),
                "held_before_focus": keyboard.held_before_focus(name),
            })
        })
        .collect();
    Ok(json!({
        "os_gamepad_backend_opens": regia_input::os_gamepad_backend_opens(),
        "keys": keys,
    }))
}

/// `Some` when the caller named keys (sorted, de-duplicated). `None` when the parameter is absent.
fn key_filter(params: &Value) -> Result<Option<Vec<String>>, RpcError> {
    let Some(items) = crate::params::opt_array(params, "keys")? else {
        return Ok(None);
    };
    let mut names = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.as_str() else {
            return Err(RpcError::wrong_type("keys", "an array of strings"));
        };
        if name.len() > MAX_KEY_BYTES {
            return Err(RpcError::invalid_params(
                "`keys` entries must be at most 64 bytes",
            ));
        }
        names.push(name.to_string());
    }
    names.sort_unstable();
    names.dedup();
    Ok(Some(names))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::prelude::*;
    use regia_input::{InputConfig, InputPlugin};
    use regia_platform::{ButtonState, InputTimestamp, KeySynthetic, KeyboardInput};

    #[test]
    fn input_state_reports_a_key_held_across_focus() {
        let mut bare = World::new();
        let missing = crate::dispatch::call_in_process(&mut bare, "input.state", json!({}))
            .expect("immediate")
            .expect_err("no Keyboard");
        assert_eq!(
            missing.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("input_not_installed")
        );
        crate::contract::assert_listed("input.state", "input_not_installed");

        let bad = state(&bare, &json!({ "keys": [1] })).expect_err("non-string");
        assert_eq!(bad.code, crate::protocol::INVALID_PARAMS);
        assert_eq!(
            bad.data.as_ref().and_then(|data| data["code"].as_str()),
            Some("F0002")
        );

        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_secs_f64(1.0 / 60.0),
        ));
        app.add_plugins(InputPlugin::without_devices(InputConfig::default()));
        let input = app
            .world_mut()
            .write_message(KeyboardInput {
                window: Entity::PLACEHOLDER,
                physical_key: "Space".into(),
                logical_key: " ".into(),
                state: ButtonState::Pressed,
                repeat: false,
                timestamp: InputTimestamp::ZERO,
            })
            .expect("KeyboardInput is registered");
        app.world_mut().write_message(KeySynthetic {
            window: Entity::PLACEHOLDER,
            input,
        });
        app.update();
        let out = crate::dispatch::call_in_process(app.world_mut(), "input.state", json!({}))
            .expect("immediate")
            .expect("state");
        crate::contract::assert_result_named("input.state", &out);
        assert_eq!(
            out["os_gamepad_backend_opens"],
            json!(regia_input::os_gamepad_backend_opens())
        );
        let keys = out["keys"].as_array().expect("keys");
        let space = keys
            .iter()
            .find(|row| row["key"] == "Space")
            .expect("Space is reported");
        assert_eq!(space["held_before_focus"], Value::Bool(true));
        assert_eq!(space["pressed"], Value::Bool(false));
        assert_eq!(space["just_pressed"], Value::Bool(false));

        let asked = state(app.world_mut(), &json!({ "keys": ["KeyZ", "Space", "Space"] })).expect("filter");
        let asked_keys = asked["keys"].as_array().expect("filtered keys");
        assert_eq!(asked_keys.len(), 2);
        assert_eq!(asked_keys[0]["key"], "KeyZ");
        assert_eq!(asked_keys[0]["pressed"], Value::Bool(false));
        assert_eq!(asked_keys[0]["held_before_focus"], Value::Bool(false));
        assert_eq!(asked_keys[1]["key"], "Space");
        assert_eq!(asked_keys[1]["held_before_focus"], Value::Bool(true));
    }
}
