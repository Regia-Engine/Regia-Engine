// SPDX-License-Identifier: MPL-2.0
//! `text.font_coverage`: per-locale script font coverage, fallback chain, Indic conjunct
//! shaping status, and optional CJK/Indic script font pack diagnostics
//! (`book/agents/script-font-coverage.md`, ADR-15348).

use regia_ecs::prelude::*;
use regia_ui::script_pack::evaluate_locale_coverage;
use regia_ui::text::TextSystem;
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError, UNSUPPORTED};

/// Maximum length of the optional `text` probe string (characters).
const MAX_PROBE_CHARS: usize = 4096;

/// Maximum length of the `locale` tag parameter (bytes).
const MAX_LOCALE_BYTES: usize = 64;

fn invalid(code: &str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    RpcError::new(INVALID_PARAMS, code, message, hint)
}

fn not_installed() -> RpcError {
    RpcError::new(
        UNSUPPORTED,
        "ui_not_installed",
        "this app has no UI text system",
        "the app needs regia_ui::UiPlugin",
    )
}

/// `text.font_coverage { locale, text? }` (ADR-15348).
///
/// Reports the active per-locale script fallback chain, whether the optional CJK/Indic
/// script font pack is required and installed, the shaped probe coverage (`covered`,
/// `missing_glyphs`, `fonts_used`, `indic_conjunct_shaped`), and a clear install message
/// when required pack fonts are missing.
#[doc(hidden)]
pub fn font_coverage(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world.contains_resource::<TextSystem>() {
        return Err(not_installed());
    }
    let locale = match params.get("locale") {
        Some(Value::String(s)) if !s.trim().is_empty() && s.len() <= MAX_LOCALE_BYTES => s.trim().to_owned(),
        _ => {
            return Err(invalid(
                "bad_locale",
                "`locale` must be a non-empty BCP 47 locale tag (up to 64 bytes)",
                "pass a locale such as \"ja\", \"zh-Hans\", \"ko\", \"hi\", \"bn\", or \"ta\"",
            ));
        }
    };
    let probe_override = match params.get("text").filter(|v| !v.is_null()) {
        None => None,
        Some(Value::String(s)) => {
            if s.chars().count() > MAX_PROBE_CHARS {
                return Err(invalid(
                    "text_too_long",
                    format!("`text` exceeds {MAX_PROBE_CHARS} characters"),
                    "pass a shorter probe string",
                ));
            }
            Some(s.clone())
        }
        Some(_) => {
            return Err(invalid(
                "bad_text",
                "`text` must be a string",
                "omit `text` to use the locale's built-in probe string",
            ));
        }
    };

    let mut text_sys = world.resource_mut::<TextSystem>();
    let report = evaluate_locale_coverage(&mut text_sys, &locale, probe_override.as_deref());

    Ok(json!({
        "locale": report.locale,
        "scripts": report.scripts,
        "fallback_chain": report.fallback_chain,
        "pack_id": report.pack_id,
        "pack_required": report.pack_required,
        "pack_installed": report.pack_installed,
        "required_pack_fonts": report.required_pack_fonts,
        "loaded_pack_fonts": report.loaded_pack_fonts,
        "missing_pack_fonts": report.missing_pack_fonts,
        "probe_text": report.probe_text,
        "covered": report.covered,
        "glyph_count": report.glyph_count,
        "missing_glyphs": report.missing_glyphs,
        "missing_codepoints": report.missing_codepoints,
        "fonts_used": report.fonts_used,
        "indic_conjunct_shaped": report.indic_conjunct_shaped,
        "message": report.message,
    }))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use regia_ui::script_pack::SCRIPT_PACK_ID;

    fn workspace_pack_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(|p| p.parent())
            .expect("workspace root")
            .join("font-packs")
            .join(SCRIPT_PACK_ID)
    }

    #[test]
    fn text_font_coverage_requires_text_system_and_validates_params() {
        let reason = |err: RpcError| -> String {
            err.data
                .as_ref()
                .and_then(|d| d["code"].as_str())
                .unwrap_or("")
                .to_owned()
        };
        let mut empty = World::new();
        let err = font_coverage(&mut empty, &json!({ "locale": "ja" })).expect_err("no ui");
        assert_eq!(reason(err), "ui_not_installed");

        let mut world = World::new();
        world.insert_resource(TextSystem::embedded_only());
        let err = font_coverage(&mut world, &json!({})).expect_err("missing locale");
        assert_eq!(reason(err), "bad_locale");

        let err = font_coverage(&mut world, &json!({ "locale": "ja", "text": 42 })).expect_err("bad text");
        assert_eq!(reason(err), "bad_text");

        let long = "a".repeat(MAX_PROBE_CHARS + 1);
        let err = font_coverage(&mut world, &json!({ "locale": "en", "text": long })).expect_err("too long");
        assert_eq!(reason(err), "text_too_long");
    }

    #[test]
    fn text_font_coverage_reports_missing_pack_and_full_coverage_once_loaded() {
        let mut world = World::new();
        world.insert_resource(TextSystem::embedded_only());

        // Missing pack case for Bengali and Tamil.
        for (locale, family) in [("bn", "Noto Sans Bengali"), ("ta", "Noto Sans Tamil")] {
            let out = font_coverage(&mut world, &json!({ "locale": locale })).expect("missing");
            assert_eq!(out["pack_required"], true);
            assert_eq!(out["pack_installed"], false);
            assert_eq!(out["covered"], false);
            assert!(out["missing_glyphs"].as_u64().unwrap_or(0) > 0);
            let msg = out["message"].as_str().expect("missing-pack message");
            assert!(msg.contains(SCRIPT_PACK_ID) && msg.contains(family), "{msg}");
        }

        // Load the optional script font pack.
        world
            .resource_mut::<TextSystem>()
            .load_script_pack_dir(&workspace_pack_dir())
            .expect("load pack");

        for (locale, expected_font, expect_indic) in [
            ("ja", "Noto Sans CJK JP", false),
            ("zh-Hans", "Noto Sans CJK SC", false),
            ("zh-Hant", "Noto Sans CJK TC", false),
            ("ko", "Noto Sans CJK KR", false),
            ("hi", "Noto Sans Devanagari", true),
            ("bn", "Noto Sans Bengali", true),
            ("ta", "Noto Sans Tamil", true),
        ] {
            let out = font_coverage(&mut world, &json!({ "locale": locale })).expect("covered");
            assert_eq!(out["pack_installed"], true, "{locale}: {out}");
            assert_eq!(out["covered"], true, "{locale}: {out}");
            assert_eq!(out["missing_glyphs"], 0, "{locale}: {out}");
            assert!(out["message"].is_null(), "{locale}: {out}");
            let used = out["fonts_used"].as_array().expect("fonts_used");
            assert!(
                used.iter().any(|v| v.as_str() == Some(expected_font)),
                "{locale}: expected {expected_font} in {used:?}"
            );
            if expect_indic {
                assert_eq!(out["indic_conjunct_shaped"], true, "{locale}: {out}");
            }
        }

        // Latin needs no optional pack.
        let en = font_coverage(&mut world, &json!({ "locale": "en" })).expect("en");
        assert_eq!(en["pack_required"], false);
        assert_eq!(en["covered"], true);
        assert!(en["message"].is_null());
    }
}
