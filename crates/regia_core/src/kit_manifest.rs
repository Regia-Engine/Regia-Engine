// SPDX-License-Identifier: MPL-2.0
//! The kit manifest format (`kit.json`, ADR-10404, KI-WD-010).
//!
//! Version 1 is the v0.7.0 manifest: no `format_version` key. Version 2 writes `format_version`
//! and may write `grid_m`, the kit grid's cell spacing in metres. The content field `version`
//! is the kit's own number and is not this format version.

use serde_json::Value;

/// Registry name (`docs/formats/format-hashes.ron`, `regia upgrade-project`).
pub const KIT_MANIFEST_FORMAT_NAME: &str = "kit-manifest";

/// Current `kit.json` format. Version 2 adds `format_version` and the optional `grid_m`.
pub const KIT_MANIFEST_FORMAT_VERSION: u32 = 2;

/// Largest `kit.json` the version probe and the migrator accept, bytes. The editor's
/// `MAX_MANIFEST_BYTES` is the same cap (ADR-10446).
pub const KIT_MANIFEST_MAX_BYTES: usize = 64 * 1024;

/// Wire names of the manifest object, in struct order. The editor test checks this against
/// `KitManifest`'s serde fields.
pub const KIT_MANIFEST_FINGERPRINT: &str =
    "kit_id,kind,class,faction,replaces,stats_from,contract,version,format_version,grid_m";

/// Versions a migrator can bring forward. Version 1 is the implicit pre-field manifest.
#[must_use]
pub fn kit_manifest_migration_sources() -> Vec<u32> {
    vec![1]
}

/// The `format_version` of a `kit.json`. A missing key is version 1.
///
/// # Errors
///
/// The bytes are not a JSON object, `format_version` is not a number, or it is 0.
/// A file over [`KIT_MANIFEST_MAX_BYTES`] is refused before it is parsed.
pub fn kit_manifest_file_version(bytes: &[u8]) -> Result<Option<u32>, String> {
    refuse_kit_manifest_over_cap(bytes)?;
    let value: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let Some(object) = value.as_object() else {
        return Err("the kit manifest is not a JSON object".into());
    };
    match object.get("format_version") {
        None => Ok(Some(1)),
        Some(found) => Ok(Some(version_number(found)?)),
    }
}

fn refuse_kit_manifest_over_cap(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > KIT_MANIFEST_MAX_BYTES {
        return Err(format!(
            "kit manifest is {} bytes, over the {KIT_MANIFEST_MAX_BYTES} byte limit",
            bytes.len()
        ));
    }
    Ok(())
}

fn version_number(found: &Value) -> Result<u32, String> {
    let Some(n) = found.as_u64() else {
        return Err("kit manifest format_version is not a version number".into());
    };
    let n = u32::try_from(n).map_err(|_| "kit manifest format_version does not fit a u32".to_string())?;
    if n == 0 {
        return Err(
            "kit manifest format_version 0 is not a version this build reads (versions start at 1)".into(),
        );
    }
    Ok(n)
}

/// `kit.json` from `from` to [`KIT_MANIFEST_FORMAT_VERSION`].
///
/// A version 1 file gains `format_version: 2` and keeps every other key, including ones this
/// build does not know. `grid_m` is not invented. A file already at version 2 is re-encoded
/// compactly so a second migrate matches the first. A newer file is refused.
///
/// # Errors
///
/// `from` or the file's own `format_version` is newer than this build reads, or the bytes are
/// not a JSON object, or the file is over [`KIT_MANIFEST_MAX_BYTES`].
pub fn migrate_kit_manifest(bytes: &[u8], from: u32) -> Result<Vec<u8>, String> {
    refuse_kit_manifest_over_cap(bytes)?;
    if from > KIT_MANIFEST_FORMAT_VERSION {
        return Err(format!(
            "kit manifest format_version {from} is newer than this build reads {KIT_MANIFEST_FORMAT_VERSION}"
        ));
    }
    let mut value: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let Some(object) = value.as_object_mut() else {
        return Err("the kit manifest is not a JSON object".into());
    };
    if let Some(found) = object.get("format_version") {
        let n = version_number(found)?;
        if n > KIT_MANIFEST_FORMAT_VERSION {
            return Err(format!(
                "kit manifest format_version {n} is newer than this build reads {KIT_MANIFEST_FORMAT_VERSION}"
            ));
        }
    }
    if from < KIT_MANIFEST_FORMAT_VERSION {
        object.insert(
            "format_version".to_string(),
            Value::from(KIT_MANIFEST_FORMAT_VERSION),
        );
    }
    serde_json::to_vec(&value).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const V1: &str = r#"{"kit_id":"gun_a","kind":"weapon","version":3,"note":"kept"}"#;

    #[test]
    fn a_v1_manifest_gains_format_version_and_keeps_its_keys() {
        assert_eq!(kit_manifest_file_version(V1.as_bytes()).expect("probe"), Some(1));
        let once = migrate_kit_manifest(V1.as_bytes(), 1).expect("migrate");
        let twice = migrate_kit_manifest(&once, KIT_MANIFEST_FORMAT_VERSION).expect("again");
        assert_eq!(once, twice, "idempotent");
        let value: Value = serde_json::from_slice(&once).expect("json");
        assert_eq!(value["format_version"], 2);
        assert_eq!(value["version"], 3);
        assert_eq!(value["note"], "kept");
        assert!(value.get("grid_m").is_none(), "grid_m is not invented");
        assert_eq!(kit_manifest_file_version(&once).expect("v2"), Some(2));
    }

    #[test]
    fn a_newer_kit_manifest_is_refused() {
        let text = br#"{"kit_id":"gun_a","format_version":3}"#;
        let err = migrate_kit_manifest(text, 3).expect_err("newer");
        assert!(err.contains("this build reads"), "{err}");
        assert!(err.contains('3'), "{err}");
    }

    /// The editor refuses `kit.json` over 64 KiB (`MAX_MANIFEST_BYTES`). The migrator and the
    /// version probe parse any slice, so `upgrade-project` accepts a file the editor will not
    /// open.
    #[test]
    fn a_kit_manifest_over_64_kib_is_refused() {
        let note = "n".repeat(64 * 1024);
        let text = format!(r#"{{"kit_id":"gun_a","kind":"weapon","version":1,"note":"{note}"}}"#);
        assert!(text.len() > 64 * 1024, "{}", text.len());
        for (what, result) in [
            ("probe", kit_manifest_file_version(text.as_bytes()).map(|_| ())),
            ("migrate", migrate_kit_manifest(text.as_bytes(), 1).map(|_| ())),
        ] {
            match result {
                Err(err) => {
                    let low = err.to_ascii_lowercase();
                    assert!(
                        low.contains("65536") || low.contains("limit") || low.contains("64"),
                        "{what} refused without a size limit: {err}"
                    );
                }
                Ok(()) => panic!(
                    "{what} accepted a kit manifest of {} bytes; the 64 KiB cap must refuse it",
                    text.len()
                ),
            }
        }
    }
}
