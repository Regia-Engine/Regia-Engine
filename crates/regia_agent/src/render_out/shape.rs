// SPDX-License-Identifier: MPL-2.0
//! Tests that the schema of the structured `render.out_start` params (`param_shapes`) and the parsers
//! accept the same values.

#![cfg(test)]

use serde_json::json;

use super::audio::{AudioRequest, check};
use crate::param_shapes::{aovs_shape, stem_bus_names};
use crate::protocol;
use crate::render_out_values::{Aov, Ease};
use crate::schema::METHODS;
use regia_app::prelude::*;
use regia_audio::Audio;

fn mixer_world() -> World {
    let mut world = World::new();
    world.insert_resource(Audio::new(&regia_audio::AudioSettings {
        headless: true,
        ..regia_audio::AudioSettings::default()
    }));
    world
}

fn method() -> &'static crate::schema::MethodSchema {
    METHODS
        .iter()
        .find(|m| m.name == "render.out_start")
        .expect("render.out_start is in the table")
}

#[test]
fn stem_enum_names_the_default_buses() {
    let names = stem_bus_names();
    for expected in [
        "Master", "Music", "Sfx", "World", "Ui", "Voice", "Ambience", "Reverb",
    ] {
        assert!(names.iter().any(|n| n == expected), "{expected} in {names:?}");
    }
}

#[test]
fn every_stem_in_the_enum_is_accepted_and_an_unknown_one_is_invalid_params() {
    let schema = method().params_json_schema();
    let listed: Vec<String> = schema["properties"]["audio"]["properties"]["stems"]["items"]["enum"]
        .as_array()
        .expect("stems enum")
        .iter()
        .map(|v| v.as_str().expect("string").to_string())
        .collect();
    assert_eq!(listed, stem_bus_names());
    let world = mixer_world();
    for bus in &listed {
        let request = AudioRequest::parse(Some(&json!({ "stems": [bus] })))
            .unwrap_or_else(|e| panic!("{bus} parses: {e}"))
            .expect("audio");
        check(&world, &request).unwrap_or_else(|e| panic!("{bus} checks: {}", e.message));
    }
    let all = AudioRequest::parse(Some(&json!({ "stems": listed })))
        .expect("all stems parse")
        .expect("audio");
    check(&world, &all).expect("all stems check together");
    let unknown = AudioRequest::parse(Some(&json!({ "stems": ["Nope"] })))
        .expect("file-safe name parses")
        .expect("audio");
    let error = check(&world, &unknown).expect_err("unknown bus");
    assert_eq!(error.code, protocol::INVALID_PARAMS);
}

#[test]
fn the_other_audio_enums_round_trip_through_the_parser() {
    let schema = method().params_json_schema();
    let props = &schema["properties"]["audio"]["properties"];
    for format in props["format"]["enum"].as_array().expect("format enum") {
        let request = json!({ "format": format });
        assert!(AudioRequest::parse(Some(&request)).is_ok(), "{format}");
    }
    for timeline in props["timeline"]["enum"].as_array().expect("timeline enum") {
        let request = json!({ "timeline": timeline });
        assert!(AudioRequest::parse(Some(&request)).is_ok(), "{timeline}");
    }
    assert!(AudioRequest::parse(Some(&json!({ "format": "mp3" }))).is_err());
    assert!(AudioRequest::parse(Some(&json!({ "timeline": "later" }))).is_err());
    for rate in [
        props["sample_rate"]["minimum"].as_u64().expect("min"),
        props["sample_rate"]["maximum"].as_u64().expect("max"),
    ] {
        assert!(AudioRequest::parse(Some(&json!({ "sample_rate": rate }))).is_ok());
    }
}

#[test]
fn aov_and_ease_enums_round_trip_through_the_parsers() {
    for aov in Aov::ALL {
        assert_eq!(Aov::parse(aov.name()), Some(aov));
    }
    for ease in Ease::ALL {
        assert_eq!(Ease::parse(ease.name()), Some(ease));
    }
    assert!(Aov::parse("normals").is_none());
    let shape = aovs_shape();
    assert_eq!(
        shape["items"]["enum"],
        json!([
            "depth",
            "id",
            "motion",
            "normal",
            "normal_view",
            "roughness",
            "metalness",
            "base_color",
            "material_id"
        ])
    );
}

#[test]
fn render_out_start_params_have_no_any_and_every_array_has_items() {
    let schema = method().params_json_schema();
    let text = schema.to_string();
    assert!(!text.contains("\"any\""), "{text}");
    for (name, prop) in schema["properties"].as_object().expect("properties") {
        assert!(prop.get("type").is_some(), "{name} untyped");
        if prop["type"] == "array" {
            assert!(prop["items"].is_object(), "{name} array without items");
        }
    }
    for name in ["audio", "aovs", "time_map", "cuts"] {
        assert!(
            schema["properties"][name]["description"].is_string(),
            "{name} keeps its description"
        );
    }
}
