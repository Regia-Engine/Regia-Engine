// SPDX-License-Identifier: MPL-2.0
//! Old and current build contracts share one neutral output and preserve configured content.

use regia_configurator::{
    Interface, JEWELRY_BUILD_V1_CART_MODE, STOREFRONT_CART_MODE, check, migrate_jewelry_build,
};
use serde_json::{Value, json};

fn current() -> Value {
    serde_json::from_str(include_str!("fixtures/jewelry-build/build-house-a.json")).expect("fixture")
}

#[test]
fn historical_and_current_builds_validate_and_migrate_without_changing_content() {
    let current = current();
    assert_eq!(current["schema"], "jewelry.build/2");
    assert_eq!(current["resolution"]["cart_mode"], STOREFRONT_CART_MODE);
    let mut old = current.clone();
    old["schema"] = json!("jewelry.build/1");
    old["resolution"]["cart_mode"] = json!(JEWELRY_BUILD_V1_CART_MODE);
    for doc in [&old, &current] {
        assert!(check(doc, Some(Interface::Build), None).is_ok());
        let bytes = serde_json::to_vec(doc).expect("JSON");
        let migrated = migrate_jewelry_build(&bytes).expect("migration");
        let value: Value = serde_json::from_slice(&migrated).expect("JSON");
        assert_eq!(value, current, "only schema and cart mode change");
        assert_eq!(migrate_jewelry_build(&migrated).expect("idempotent"), migrated);
    }
    assert_eq!(old["schema"], "jewelry.build/1", "validation leaves input alone");
}

#[test]
fn obsolete_or_unknown_v2_cart_modes_are_refused_with_or_without_schema_validation() {
    let refused: Value = serde_json::from_str(include_str!("fixtures/jewelry-build/build-not-sold.json"))
        .expect("refused fixture");
    for initial in [current(), refused] {
        for mode in [JEWELRY_BUILD_V1_CART_MODE, "unknown_cart"] {
            let mut doc = initial.clone();
            doc["resolution"]["cart_mode"] = json!(mode);
            let errors = check(&doc, Some(Interface::Build), None).expect_err("invalid v2 cart mode");
            assert!(
                errors.iter().any(|e| e.path == "/resolution/cart_mode"),
                "{errors:?}"
            );
        }
    }
}

#[cfg(feature = "validate")]
#[test]
fn historical_build_can_be_checked_against_its_published_schema_override() {
    let mut old = current();
    old["schema"] = json!("jewelry.build/1");
    old["resolution"]["cart_mode"] = json!(JEWELRY_BUILD_V1_CART_MODE);
    let mut schema: Value =
        serde_json::from_str(Interface::Build.schema_text().expect("schema")).expect("schema JSON");
    schema["properties"]["schema"]["const"] = json!("jewelry.build/1");
    *schema
        .pointer_mut("/$defs/resolution/properties/cart_mode/enum")
        .expect("shipped resolution enum") = json!([JEWELRY_BUILD_V1_CART_MODE, "manual_line"]);
    let schema = regia_configurator::Schema::compile(schema).expect("published v1 schema");
    assert!(check(&old, Some(Interface::Build), Some(&schema)).is_ok());
}

#[test]
fn frozen_v1_bytes_load_and_migrate_preserving_every_other_field() {
    let bytes = include_bytes!("../../regia_agent/tests/fixtures/format-corpus/jewelry-build/v1.json");
    let mut original: Value = serde_json::from_slice(bytes).expect("frozen v1 JSON");
    assert_eq!(original["schema"], "jewelry.build/1");
    assert_eq!(original["resolution"]["cart_mode"], JEWELRY_BUILD_V1_CART_MODE);
    assert!(check(&original, Some(Interface::Build), None).is_ok());
    let migrated = migrate_jewelry_build(bytes).expect("frozen bytes migrate");
    let current: Value = serde_json::from_slice(&migrated).expect("current JSON");
    original["schema"] = json!("jewelry.build/2");
    original["resolution"]["cart_mode"] = json!(STOREFRONT_CART_MODE);
    assert_eq!(current, original);
    assert!(check(&current, Some(Interface::Build), None).is_ok());
    assert_eq!(migrate_jewelry_build(&migrated).expect("idempotent"), migrated);
    for interface in [
        Interface::PartKit,
        Interface::MaterialLibrary,
        Interface::ProductPackage,
    ] {
        assert_eq!(interface.format_version(), 1, "existing kits keep their major");
    }
}

#[test]
fn escaped_schema_ids_are_discovered_validated_and_migrated_consistently() {
    let old = include_str!("../../regia_agent/tests/fixtures/format-corpus/jewelry-build/v1.json");
    for id in [r"jewelry.build\/1", r"jewelry.\u0062uild/1"] {
        let escaped = old.replace("jewelry.build/1", id);
        assert_eq!(
            Interface::Build.probe_file_version(escaped.as_bytes()),
            Ok(Some(1))
        );
        assert_eq!(
            regia_configurator::check_bytes(escaped.as_bytes(), None, None),
            Ok(Interface::Build)
        );
        let migrated = migrate_jewelry_build(escaped.as_bytes()).expect("escaped schema migrates");
        assert_eq!(Interface::Build.probe_file_version(&migrated), Ok(Some(2)));
        assert_eq!(migrate_jewelry_build(&migrated).expect("idempotent"), migrated);
    }
}

#[test]
fn byte_migration_keeps_the_readers_inclusive_input_limit() {
    let old = include_bytes!("../../regia_agent/tests/fixtures/format-corpus/jewelry-build/v1.json");
    let limit = regia_configurator::MAX_FILE_BYTES;
    let mut bytes = Vec::with_capacity(limit + 1);
    bytes.extend_from_slice(old);
    bytes.resize(limit, b' ');
    assert_eq!(
        regia_configurator::check_bytes(&bytes, None, None),
        Ok(Interface::Build)
    );
    let migrated = migrate_jewelry_build(&bytes).expect("valid save at the byte limit");
    assert_eq!(
        regia_configurator::check_bytes(&migrated, None, None),
        Ok(Interface::Build)
    );
    bytes.push(b' ');
    let error = migrate_jewelry_build(&bytes).expect_err("one byte over the input limit");
    assert!(error.contains(&limit.to_string()), "{error}");
    let errors = regia_configurator::check_bytes(&bytes, None, None).expect_err("same reader limit");
    assert_eq!(errors[0].reason, "contract_too_large");
}
