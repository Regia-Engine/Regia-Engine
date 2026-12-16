// SPDX-License-Identifier: MPL-2.0
//! `jewelry.build` v1 → v2 (ADR-10521).
//!
//! v2 writes [`STOREFRONT_CART_MODE`]. A v1 file is the same document with the
//! schema id `jewelry.build/1` and, when it used the old cart spelling, that
//! spelling in `resolution.cart_mode`. [`migrate_jewelry_build`] rewrites those
//! two fields and leaves every other byte of meaning alone. A file already at
//! v2 is returned unchanged, so a second `regia upgrade-project --write` does
//! not touch it. The v1 cart spelling is not valid in a v2 document: the
//! schema's enum is the new word only.

use serde_json::Value;

use crate::{BUILD_FORMAT_VERSION, Interface, MAX_FILE_BYTES, parse_schema_id};

/// Wire name of the storefront cart mode (`resolution.cart_mode` and an option
/// graph's `cart.mode`).
pub const STOREFRONT_CART_MODE: &str = "storefront_lines";

/// The jewelry.build/1 wire spelling of [`STOREFRONT_CART_MODE`].
///
/// Readers of a v1 build, and of an option-graph record that still uses this
/// spelling, accept it as [`STOREFRONT_CART_MODE`]. Writers do not emit it.
pub const JEWELRY_BUILD_V1_CART_MODE: &str = "shopify_lines";

/// Majors [`migrate_jewelry_build`] rewrites into [`BUILD_FORMAT_VERSION`].
pub fn build_migration_sources() -> Vec<u32> {
    vec![1]
}

/// Rewrite a jewelry.build/1 value into the current document.
///
/// A value that is already current, or that is not a v1 build, is cloned
/// unchanged. In particular a v2 document that still carries
/// [`JEWELRY_BUILD_V1_CART_MODE`] is not rewritten: that spelling is invalid at
/// v2 and the schema rejects it.
pub fn migrate_build_value(value: &Value) -> Value {
    let Some(id) = value.get("schema").and_then(Value::as_str) else {
        return value.clone();
    };
    let Some((name, major)) = parse_schema_id(id) else {
        return value.clone();
    };
    if name != Interface::Build.wire_name() || major != 1 {
        return value.clone();
    }
    let mut out = value.clone();
    let Some(obj) = out.as_object_mut() else {
        return value.clone();
    };
    obj.insert("schema".to_owned(), Value::String(Interface::Build.schema_id()));
    if let Some(resolution) = obj.get_mut("resolution").and_then(Value::as_object_mut)
        && resolution.get("cart_mode").and_then(Value::as_str) == Some(JEWELRY_BUILD_V1_CART_MODE)
    {
        resolution.insert(
            "cart_mode".to_owned(),
            Value::String(STOREFRONT_CART_MODE.to_owned()),
        );
    }
    out
}

/// `regia upgrade-project` migrator for `jewelry-build`.
///
/// v2 bytes are returned as they were read. v1 is pretty-printed JSON at v2
/// (schema id, and the cart mode when it is the v1 spelling). A second call on
/// that output returns those bytes unchanged. A newer major, or a major older
/// than v1, is an error that names the version. Inputs larger than [`MAX_FILE_BYTES`]
/// are refused before parsing, as in the contract byte reader.
pub fn migrate_jewelry_build(bytes: &[u8]) -> Result<Vec<u8>, String> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "jewelry.build: {} bytes, at most {MAX_FILE_BYTES}",
            bytes.len()
        ));
    }
    let value: Value = serde_json::from_slice(bytes).map_err(|e| format!("jewelry.build: not JSON: {e}"))?;
    let id = value
        .get("schema")
        .and_then(Value::as_str)
        .ok_or_else(|| "jewelry.build: no schema string".to_owned())?;
    let (name, major) =
        parse_schema_id(id).ok_or_else(|| format!("jewelry.build: `{id}` is not jewelry.<name>/<major>"))?;
    if name != Interface::Build.wire_name() {
        return Err(format!("jewelry.build: `{id}` is not a build document"));
    }
    if major == BUILD_FORMAT_VERSION {
        return Ok(bytes.to_vec());
    }
    if major > BUILD_FORMAT_VERSION {
        return Err(format!(
            "jewelry.build/{major} is a newer version than this engine reads (major {BUILD_FORMAT_VERSION}); upgrade the engine"
        ));
    }
    if major != 1 {
        return Err(format!(
            "jewelry.build/{major} is an older version than this engine reads (major {BUILD_FORMAT_VERSION}); upgrade the file"
        ));
    }
    let migrated = migrate_build_value(&value);
    let mut out = serde_json::to_vec_pretty(&migrated).map_err(|e| e.to_string())?;
    if !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A v1 document migrates to `storefront_lines` once, then not again.
    #[test]
    fn reads_historical_cart_mode_as_storefront_lines() {
        let v1 = json!({
            "schema": "jewelry.build/1",
            "resolution": {"cart_mode": JEWELRY_BUILD_V1_CART_MODE, "orderable": false}
        });
        let bytes = serde_json::to_vec(&v1).expect("json");
        let once = migrate_jewelry_build(&bytes).expect("v1 migrates");
        let doc: Value = serde_json::from_slice(&once).expect("json");
        assert_eq!(doc["schema"], Interface::Build.schema_id());
        assert_eq!(doc["resolution"]["cart_mode"], STOREFRONT_CART_MODE);
        let twice = migrate_jewelry_build(&once).expect("second pass");
        assert_eq!(twice, once, "a v2 file is not rewritten");

        let manual = json!({
            "schema": "jewelry.build/1",
            "resolution": {"cart_mode": "manual_line"}
        });
        let manual_bytes = serde_json::to_vec(&manual).expect("json");
        let migrated = migrate_jewelry_build(&manual_bytes).expect("manual line");
        let manual_doc: Value = serde_json::from_slice(&migrated).expect("json");
        assert_eq!(manual_doc["schema"], "jewelry.build/2");
        assert_eq!(manual_doc["resolution"]["cart_mode"], "manual_line");

        let current = json!({
            "schema": "jewelry.build/2",
            "resolution": {"cart_mode": STOREFRONT_CART_MODE}
        });
        let raw = serde_json::to_vec(&current).expect("json");
        assert_eq!(migrate_jewelry_build(&raw).expect("current"), raw);

        // A v2 document that still uses the v1 spelling is not rewritten.
        let stale = json!({
            "schema": "jewelry.build/2",
            "resolution": {"cart_mode": JEWELRY_BUILD_V1_CART_MODE}
        });
        let stale_bytes = serde_json::to_vec(&stale).expect("json");
        assert_eq!(
            migrate_jewelry_build(&stale_bytes).expect("stale v2"),
            stale_bytes
        );

        let future = migrate_jewelry_build(br#"{"schema":"jewelry.build/3"}"#).expect_err("v3");
        assert!(future.contains('3'), "{future}");
        assert!(future.to_ascii_lowercase().contains("version"), "{future}");
        let older = migrate_jewelry_build(br#"{"schema":"jewelry.build/0"}"#).expect_err("v0");
        assert!(older.contains("version"), "{older}");
    }

    /// A real v1 build (the current fixture, stamped back to v1) passes `check`,
    /// and major 3 is refused with the version named.
    #[test]
    fn v1_build_checks_and_a_future_major_is_refused() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/jewelry-build/build-house-a.json");
        let text = std::fs::read_to_string(path).expect("fixture");
        let mut doc: Value = serde_json::from_str(&text).expect("json");
        doc["schema"] = json!("jewelry.build/1");
        doc["resolution"]["cart_mode"] = json!(JEWELRY_BUILD_V1_CART_MODE);
        assert!(
            crate::check(&doc, Some(Interface::Build), None).is_ok(),
            "a v1 build still checks"
        );
        doc["schema"] = json!("jewelry.build/3");
        let err = crate::check(&doc, Some(Interface::Build), None).expect_err("v3");
        let message = err[0].message.to_ascii_lowercase();
        assert!(message.contains('3') || err[0].message.contains('3'), "{err:?}");
        assert!(
            message.contains("version") || message.contains("newer") || message.contains("upgrade"),
            "{err:?}"
        );
    }
}
