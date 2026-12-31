// SPDX-License-Identifier: MPL-2.0
//! Read-only physical keyboard preset discovery (ADR-8034) and the live keyboard's OS layout
//! lookups (`input.keyboard_keymap`, ADR-14602).

use regia_ecs::prelude::World;
use regia_input::{KeyCode, Keyboard, KeyboardLayout};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError, UNSUPPORTED};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    layout: String,
}

fn bad_params(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "keyboard_layout_bad_params",
        format!("invalid keyboard layout parameters: {detail}"),
        "pass {\"layout\":\"colemak\"}; supported layouts: qwerty, colemak, azerty, colemak_dh, azerty_be, azerty_afnor",
    )
}

#[doc(hidden)]
pub fn preset(params: &Value) -> Result<Value, RpcError> {
    let params: Params = serde_json::from_value(params.clone()).map_err(bad_params)?;
    let layout = KeyboardLayout::parse(&params.layout).ok_or_else(|| {
        bad_params("unknown layout; use qwerty, colemak, azerty, colemak_dh, azerty_be or azerty_afnor")
    })?;
    let keys: Vec<Value> = layout
        .keys()
        .map(|(label, physical_key)| json!({ "label": label, "physical_key": physical_key }))
        .collect();
    let extended: Vec<Value> = layout
        .extended_keys()
        .map(|(label, physical_key)| json!({ "label": label, "physical_key": physical_key }))
        .collect();
    Ok(json!({
        "layout": layout.name(),
        "layouts": KeyboardLayout::ALL.map(KeyboardLayout::name),
        "keys": keys,
        "extended_keys": extended,
        "movement": layout.movement_keys(),
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeymapParams {
    #[serde(default)]
    logical: Option<String>,
    #[serde(default)]
    physical: Option<String>,
}

fn keymap_bad_params(detail: impl std::fmt::Display) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "keyboard_keymap_bad_params",
        format!("invalid keyboard keymap parameters: {detail}"),
        "pass {}, {\"logical\":\"a\"} or {\"physical\":\"KeyQ\"}",
    )
}

/// `input.keyboard_keymap {logical?, physical?}`: the live [`Keyboard`]'s layout answers.
#[doc(hidden)]
pub fn keymap(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let params: KeymapParams = serde_json::from_value(params.clone()).map_err(keymap_bad_params)?;
    let keyboard = world.get_resource::<Keyboard>().ok_or_else(|| {
        RpcError::new(
            UNSUPPORTED,
            "F0013",
            "the app has no input layer (no Keyboard resource)",
            "add regia_input::InputPlugin to the app",
        )
    })?;
    let entries: Vec<Value> = match keyboard.keymap() {
        Some(keymap) => keymap
            .entries()
            .iter()
            .map(|entry| {
                json!({
                    "physical_key": entry.physical(),
                    "logical_key": entry.logical(),
                    "label": entry.label(),
                })
            })
            .collect(),
        None => {
            let preset = keyboard.preset();
            preset
                .keys()
                .chain(preset.extended_keys())
                .map(|(label, physical)| {
                    json!({
                        "physical_key": physical,
                        "logical_key": label.to_lowercase(),
                        "label": label.to_lowercase(),
                    })
                })
                .collect()
        }
    };
    let mut out = json!({
        "generation": keyboard.layout_generation(),
        "name": keyboard.layout_name(),
        "source": keyboard.layout_source().name(),
        "preset": keyboard.preset().name(),
        "entries": entries,
    });
    if let Some(logical) = &params.logical {
        let keys: Vec<String> = keyboard
            .physical_keys(logical)
            .into_iter()
            .map(|key| key.as_str().to_owned())
            .collect();
        out["physical_keys"] = json!(keys);
    }
    if let Some(physical) = &params.physical {
        out["label"] = json!(keyboard.label_of(&KeyCode::new(physical.as_str())));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_layout_presets_through_dispatcher() {
        let mut world = World::new();
        for (layout, label, key) in [
            ("colemak", "F", "KeyE"),
            ("azerty", "Z", "KeyW"),
            ("qwerty", "W", "KeyW"),
            ("colemak_dh", "M", "KeyH"),
            ("azerty_be", "=", "Slash"),
            ("azerty_afnor", ";", "Slash"),
        ] {
            let out = crate::dispatch::call_in_process(
                &mut world,
                "input.keyboard_layout",
                json!({ "layout": layout }),
            )
            .expect("immediate")
            .expect("preset without an input plugin");
            assert_eq!(out["layout"], layout);
            let keys = out["keys"].as_array().expect("keys");
            assert_eq!(keys.len(), 30);
            assert!(
                keys.iter()
                    .any(|row| row["label"] == label && row["physical_key"] == key)
            );
            assert_eq!(out["layouts"].as_array().map(Vec::len), Some(6));
            let extended = out["extended_keys"].as_array().expect("extended keys");
            assert!(
                extended
                    .iter()
                    .any(|row| row["label"] == "1" && row["physical_key"] == "Digit1"),
                "{layout}: the number row"
            );
            assert!(extended.len() >= 17, "{layout}: {}", extended.len());
            assert_eq!(out["movement"]["Keys2D"]["up"], "KeyW");
            assert_eq!(out["movement"]["Keys2D"]["down"], "KeyS");
            assert_eq!(out["movement"]["Keys2D"]["left"], "KeyA");
            assert_eq!(out["movement"]["Keys2D"]["right"], "KeyD");
        }
    }

    #[test]
    fn keyboard_layout_rejects_invalid_parameters() {
        for params in [
            json!({}),
            json!({ "layout": "unknown" }),
            json!({ "layout": 42 }),
            json!({ "layout": null }),
            json!({ "layout": "colemak", "apply": true }),
        ] {
            let error = preset(&params).expect_err("invalid parameters");
            assert_eq!(error.code, INVALID_PARAMS);
            assert_eq!(error.data.expect("data")["code"], "keyboard_layout_bad_params");
        }
        assert_eq!(
            preset(&json!({ "layout": "COLEMAK" })).expect("case")["layout"],
            "colemak"
        );
    }

    #[test]
    fn keyboard_keymap_answers_from_the_live_keyboard() {
        let mut world = World::new();
        let missing = crate::dispatch::call_in_process(&mut world, "input.keyboard_keymap", json!({}))
            .expect("immediate")
            .expect_err("no input layer");
        assert_eq!(missing.data.expect("data")["code"], "F0013");

        let mut keyboard = Keyboard::default();
        keyboard.set_keymap(regia_platform::OsKeymap::new(
            Some("French".into()),
            vec![
                regia_platform::KeymapEntry::new("KeyQ", "a"),
                regia_platform::KeymapEntry::new("KeyA", "q"),
                regia_platform::KeymapEntry::new("BracketLeft", "Dead(Some('^'))"),
            ],
        ));
        world.insert_resource(keyboard);
        let out = crate::dispatch::call_in_process(
            &mut world,
            "input.keyboard_keymap",
            json!({ "logical": "a", "physical": "BracketLeft" }),
        )
        .expect("immediate")
        .expect("keymap");
        assert_eq!(out["source"], "os");
        assert_eq!(out["name"], "French");
        assert_eq!(out["generation"], 1);
        assert_eq!(out["physical_keys"], json!(["KeyQ"]));
        assert_eq!(out["label"], "^");
        assert_eq!(out["entries"].as_array().map(Vec::len), Some(3));
        assert_eq!(out["entries"][2]["logical_key"], "Dead(Some('^'))");

        world.insert_resource(Keyboard::default());
        let preset = crate::dispatch::call_in_process(
            &mut world,
            "input.keyboard_keymap",
            json!({ "physical": "F1" }),
        )
        .expect("immediate")
        .expect("preset");
        assert_eq!(preset["source"], "preset");
        assert_eq!(preset["name"], "qwerty");
        assert_eq!(preset["label"], Value::Null);
        assert!(preset.get("physical_keys").is_none());

        for params in [json!({ "logical": 1 }), json!({ "apply": true })] {
            let error = keymap(&mut world, &params).expect_err("invalid parameters");
            assert_eq!(error.code, INVALID_PARAMS);
            assert_eq!(error.data.expect("data")["code"], "keyboard_keymap_bad_params");
        }
    }
}
