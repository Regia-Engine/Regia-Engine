// SPDX-License-Identifier: MPL-2.0
//! `input.joysticks`: list every connected gamepad-class device with what the backend reported
//! about it (mapping source, OS name, USB ids, native codes of the standard-layout elements) and
//! the live values of its raw elements (`GamepadAxis::Raw` / `GamepadButton::Raw`), so a flight
//! stick, throttle or wheel can be bound by native code (book `agents/input-joysticks.md`,
//! ADR-16514). `raw_for_mapped` switches on the raw twin of named elements as well.

use regia_ecs::prelude::*;
use regia_input::{Gamepads, Pad};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Params {
    raw_for_mapped: Option<bool>,
}

fn bad_params(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "input_joysticks_bad_params",
        format!("bad `input.joysticks` parameters: {detail}"),
        "pass { raw_for_mapped: true }, or nothing to read",
    )
}

/// One device as JSON. Codes are written both as numbers and as `0x` hex strings, the form the
/// playtest names (`raw:0x23`) and the book use.
fn pad_json(device: u64, pad: &Pad) -> Value {
    let info = &pad.info;
    let axis_codes: Vec<Value> = info
        .axis_codes
        .iter()
        .map(|(axis, code)| json!({"axis": format!("{axis:?}"), "code": code, "hex": format!("{code:#x}")}))
        .collect();
    let button_codes: Vec<Value> = info
        .button_codes
        .iter()
        .map(|(button, code)| {
            json!({"button": format!("{button:?}"), "code": code, "hex": format!("{code:#x}")})
        })
        .collect();
    let raw_axes: Vec<Value> = pad
        .raw_axes()
        .map(|(code, value)| json!({"code": code, "hex": format!("{code:#x}"), "value": value}))
        .collect();
    let raw_buttons: Vec<Value> = pad
        .raw_buttons()
        .map(|(code, state)| {
            json!({
                "code": code,
                "hex": format!("{code:#x}"),
                "value": state.value,
                "pressed": state.value >= regia_input::BUTTON_THRESHOLD,
            })
        })
        .collect();
    json!({
        "device": device,
        "name": pad.name,
        "mapping": info.mapping.as_str(),
        "os_name": info.os_name,
        "vendor_id": info.vendor_id,
        "product_id": info.product_id,
        "axis_codes": axis_codes,
        "button_codes": button_codes,
        "raw_axes": raw_axes,
        "raw_buttons": raw_buttons,
    })
}

fn snapshot(world: &World) -> Value {
    let pads = world.get_resource::<Gamepads>();
    let devices: Vec<Value> = pads
        .map(|pads| pads.pads().map(|(device, pad)| pad_json(device, pad)).collect())
        .unwrap_or_default();
    json!({
        "devices": devices,
        "raw_for_mapped": pads.is_some_and(Gamepads::raw_for_mapped),
        "live": pads.is_some(),
    })
}

/// `input.joysticks { raw_for_mapped? }`: with no parameters it only reports.
#[doc(hidden)]
pub fn joysticks(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let params: Params = match params {
        Value::Null => Params::default(),
        Value::Object(_) => serde_json::from_value(params.clone()).map_err(bad_params)?,
        _ => return Err(bad_params("expected an object")),
    };
    if let Some(on) = params.raw_for_mapped {
        let Some(mut pads) = world.get_resource_mut::<Gamepads>() else {
            return Err(RpcError::new(
                INVALID_PARAMS,
                "input_joysticks_no_input",
                "this world has no gamepad input (`Gamepads` resource)",
                "call it in a running game with InputPlugin, or omit raw_for_mapped to read",
            ));
        };
        pads.set_raw_for_mapped(on);
    }
    Ok(snapshot(world))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_input::{PadInfo, PadMapping};
    use regia_platform::{GamepadAxis, GamepadAxisChanged, GamepadButton, GamepadButtonChanged};

    fn app() -> regia_app::App {
        let mut app = regia_app::App::new();
        app.add_message::<regia_platform::GamepadConnected>()
            .add_message::<regia_platform::GamepadDisconnected>()
            .add_message::<GamepadButtonChanged>()
            .add_message::<GamepadAxisChanged>()
            .add_message::<regia_platform::GamepadMotion>()
            .add_message::<regia_platform::RumbleRequest>()
            .init_resource::<Gamepads>()
            .init_resource::<regia_input::LastUsedDevice>()
            .add_systems(regia_app::PreUpdate, regia_input::update_gamepads);
        app.insert_resource(crate::safety::AgentPermissions::default());
        app
    }

    #[test]
    fn lists_a_stick_with_its_info_and_raw_elements() {
        let mut app = app();
        app.world_mut().write_message(regia_platform::GamepadConnected {
            device: 7,
            name: "test stick".into(),
        });
        app.world_mut().write_message(GamepadAxisChanged {
            device: 7,
            axis: GamepadAxis::Raw(0x23),
            value: -0.5,
        });
        app.world_mut().write_message(GamepadButtonChanged {
            device: 7,
            button: GamepadButton::Raw(0x2c),
            state: regia_platform::ButtonState::Pressed,
            value: 1.0,
        });
        app.update();
        let mut info = PadInfo::new(PadMapping::Unmapped);
        info.vendor_id = Some(0x1234);
        info.axis_codes.insert(GamepadAxis::LeftStickX, 0x0003_0000);
        app.world_mut().resource_mut::<Gamepads>().describe_pad(7, info);

        let out = crate::dispatch::call_in_process(app.world_mut(), "input.joysticks", json!({}))
            .expect("dispatch")
            .expect("read");
        let stick = &out["devices"][0];
        assert_eq!(stick["device"], 7);
        assert_eq!(stick["name"], "test stick");
        assert_eq!(stick["mapping"], "unmapped");
        assert_eq!(stick["vendor_id"], 0x1234);
        assert_eq!(stick["axis_codes"][0]["axis"], "LeftStickX");
        assert_eq!(stick["axis_codes"][0]["hex"], "0x30000");
        assert_eq!(stick["raw_axes"][0]["code"], 0x23);
        assert_eq!(stick["raw_axes"][0]["hex"], "0x23");
        assert_eq!(stick["raw_axes"][0]["value"], -0.5);
        assert_eq!(stick["raw_buttons"][0]["code"], 0x2c);
        assert_eq!(stick["raw_buttons"][0]["pressed"], true);
        assert_eq!(out["raw_for_mapped"], false);
        assert_eq!(out["live"], true);
    }

    #[test]
    fn raw_for_mapped_switches_the_live_setting() {
        let mut app = app();
        let out = crate::dispatch::call_in_process(
            app.world_mut(),
            "input.joysticks",
            json!({"raw_for_mapped": true}),
        )
        .expect("dispatch")
        .expect("set");
        assert_eq!(out["raw_for_mapped"], true);
        assert!(app.world().resource::<Gamepads>().raw_for_mapped());
    }

    #[test]
    fn rejects_bad_params_and_a_world_without_input() {
        let mut world = World::new();
        for (bad, want) in [
            (json!({"raw_for_mapped": 1}), "input_joysticks_bad_params"),
            (json!({"raw": true}), "input_joysticks_bad_params"),
            (json!([]), "input_joysticks_bad_params"),
            (json!({"raw_for_mapped": true}), "input_joysticks_no_input"),
        ] {
            let err = joysticks(&mut world, &bad).expect_err("bad");
            assert_eq!(err.data.expect("data")["code"], json!(want), "{bad}");
        }
        let out = joysticks(&mut world, &json!({})).expect("read");
        assert_eq!(out["live"], false);
        assert_eq!(out["devices"], json!([]));
    }
}
