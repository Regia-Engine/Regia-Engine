// SPDX-License-Identifier: MPL-2.0
//! A part kit's `cut_type` is read strictly: a missing one or one outside the part kit contract is a
//! typed error that names the cut and the string, never a round brilliant in disguise.

use regia_looks::{CutType, FacetFamily, GemCut, Library, LookError};
use serde_json::json;

/// A kit entry with the planes of a real stand-in cut, so only `cut_type` varies.
fn entry(cut_type: Option<&str>) -> serde_json::Value {
    let mut entry = GemCut::new(CutType::Princess, [3.0, 3.0])
        .expect("the princess has a stand-in")
        .to_kit_entry("cut-under-test")
        .expect("convex");
    match cut_type {
        Some(name) => entry["cut_type"] = json!(name),
        None => {
            entry.as_object_mut().expect("object").remove("cut_type");
        }
    }
    entry
}

#[test]
fn a_missing_cut_type_is_a_missing_field_naming_the_cut() {
    let err = GemCut::from_kit_entry(&entry(None)).expect_err("missing cut_type");
    assert_eq!(err.code(), "material_missing_field");
    assert_eq!(
        err,
        LookError::MissingField {
            material: "cut-under-test".into(),
            field: "cut_type".into(),
        }
    );
    for wrong_type in [json!(3), json!(null), json!(["princess"])] {
        let mut e = entry(Some("princess"));
        e["cut_type"] = wrong_type.clone();
        let err = GemCut::from_kit_entry(&e).expect_err("wrong type");
        assert_eq!(err.code(), "material_missing_field", "cut_type {wrong_type}");
        assert!(err.to_string().contains("cut-under-test"), "{err}");
    }
}

#[test]
fn an_unknown_cut_type_is_a_typed_error_naming_the_cut_and_the_string() {
    for name in [
        "ovl",
        "Princess",
        "princess ",
        "brilliant",
        "square",
        "solitaire",
        "",
    ] {
        let err = GemCut::from_kit_entry(&entry(Some(name))).expect_err("unknown cut_type");
        assert_eq!(err.code(), "material_unknown_cut", "cut_type {name:?}");
        assert_eq!(
            err,
            LookError::UnknownCut {
                material: "cut-under-test".into(),
                cut_type: name.into(),
            }
        );
        let text = err.to_string();
        assert!(text.contains("cut-under-test"), "{text}");
        assert!(text.contains(name), "{text}");
    }
}

#[test]
fn cut_type_matches_the_part_kit_contract_schema() {
    let schema_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../docs/formats/jewelry-part-kit.schema.json");
    let text = std::fs::read_to_string(&schema_path).expect("schema file");
    let schema: serde_json::Value = serde_json::from_str(&text).expect("schema json");
    let contract: Vec<&str> = schema
        .pointer("/$defs/gem_cut/properties/cut_type/enum")
        .and_then(serde_json::Value::as_array)
        .expect("cut_type enum")
        .iter()
        .map(|v| v.as_str().expect("string"))
        .collect();
    let implemented: Vec<&str> = CutType::ALL.iter().map(|c| c.as_str()).collect();
    assert_eq!(
        implemented, contract,
        "CutType::ALL must match jewelry-part-kit.schema.json in order"
    );
    for name in &contract {
        let parsed = CutType::parse(name).unwrap_or_else(|| panic!("{name} failed to parse"));
        assert_eq!(parsed.as_str(), *name);
        if parsed.has_stand_in() {
            let ratio = parsed.length_to_width().expect("ratio");
            let cut = GemCut::new(parsed, [3.0 * ratio, 3.0]).expect("stand-in builds");
            assert!(cut.mesh().signed_volume() > 0.0, "{name} volume");
        } else {
            let err = GemCut::new(parsed, [3.0, 3.0]).expect_err("no stand-in");
            assert_eq!(err.code(), "material_not_drawable", "{name}");
        }
    }
}

#[test]
fn facet_family_does_not_fall_back_for_unknown_cuts() {
    for cut in CutType::ALL {
        assert_eq!(FacetFamily::of_cut(cut.as_str()), Some(cut.facet_family()));
    }
    for bad in ["ovl", "square", "Princess", "", "brilliant"] {
        assert_eq!(FacetFamily::of_cut(bad), None, "{bad:?}");
    }
}

#[test]
fn agent_surface_reports_kit_entry_cut_errors() {
    let lib = Library::builtin().expect("builtin");
    let err = regia_looks::agent::handle(&lib, "looks.cut", &json!({ "kit_entry": entry(Some("ovl")) }))
        .expect_err("unknown cut");
    assert_eq!(err.code, "material_unknown_cut");
    assert!(err.message.contains("cut-under-test"));
    assert!(err.message.contains("ovl"));

    let err = regia_looks::agent::handle(&lib, "looks.cut", &json!({ "kit_entry": entry(None) }))
        .expect_err("missing cut");
    assert_eq!(err.code, "material_missing_field");
    assert!(err.message.contains("cut-under-test"));
}
