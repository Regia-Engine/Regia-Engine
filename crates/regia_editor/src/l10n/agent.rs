// SPDX-License-Identifier: MPL-2.0
//! The editor-language agent methods (`docs/specs/126-editor-localization.md` § 12):
//! `editor.set_language`, `editor.get_language` and `editor.l10n_missing_keys`. Book page:
//! `book/agents/editor-language.md`.
//!
//! Handlers read the [`EditorLanguageState`] mirror and queue an [`EditorLanguageRequest`]; they
//! never touch the drawing thread's localization (spec § 7.1). Language and preferences are not
//! scene edits and never reach the undo stack.

use regia_agent::protocol::{INTERNAL_ERROR, INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::runtime::{
    self, EditorLanguageRequest, EditorLanguageState, LANGUAGE_PREF, LanguageError, LanguageSource,
    SYSTEM_LANGUAGE,
};
use crate::editor_prefs::{EditorConfigPaths, EditorPreferences, PrefValue, PrefsStore};
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/editor-language.md";

/// The error code for text that is not a language tag.
pub const BAD_TAG: &str = "l10n_bad_language_tag";
/// The error code for a tag no loaded catalog matches.
pub const UNKNOWN_LANGUAGE: &str = "l10n_unknown_language";
/// The error code for a preference write that failed after the switch was queued.
pub const PREF_WRITE_FAILED: &str = "l10n_pref_write_failed";

/// Uses the language methods' parameter-error code while preserving type diagnostics.
fn coded_params(mut error: RpcError) -> RpcError {
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("code".into(), json!("invalid_params"));
    }
    error
}

/// An optional string parameter; a present value of another type is refused.
fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(coded_params(RpcError::wrong_type(key, "a string"))),
    }
}

/// `error` as an agent error; an unknown language lists the selectable tags in `data.available`.
fn language_error(error: &LanguageError, available: &[String]) -> RpcError {
    match error {
        LanguageError::BadTag(_) => RpcError::new(INVALID_PARAMS, BAD_TAG, error.to_string(), HINT),
        LanguageError::Unknown(_) | LanguageError::Unloadable { .. } => {
            let mut err = RpcError::new(NOT_FOUND, UNKNOWN_LANGUAGE, error.to_string(), HINT);
            if let Some(Value::Object(data)) = err.data.as_mut() {
                data.insert("available".into(), json!(available));
            }
            err
        }
    }
}

/// The selectable tags: the mirror's, plus override catalogs added to the config directory since
/// the mirror was built (the next pass loads them before it switches).
fn selectable(world: &World, mirror: &EditorLanguageState) -> Vec<String> {
    let mut tags = mirror.tags();
    if let Some(dir) = world
        .get_resource::<EditorConfigPaths>()
        .and_then(|p| p.dir.as_deref())
    {
        for tag in runtime::override_tags(dir) {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
    }
    tags
}

fn set_language(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let raw = opt_str(params, "language")?
        .ok_or_else(|| coded_params(RpcError::invalid_params("`language` is required")))?;
    let persist = crate::data_panels::opt_bool(params, "persist")
        .map_err(coded_params)?
        .unwrap_or(false);
    let mirror = runtime::current_state(world);
    let available = selectable(world, &mirror);
    let language = runtime::match_available(&available, &mirror.system_language, raw)
        .map_err(|e| language_error(&e, &available))?;
    // The form the request and the preference keep: `system`, or the cleaned tag as asked
    // (`fr-CA` stays `fr-CA`, so a later `fr-CA` catalog is picked up).
    let asked = if raw.trim().eq_ignore_ascii_case(SYSTEM_LANGUAGE) {
        SYSTEM_LANGUAGE.to_owned()
    } else {
        runtime::language_tag(raw).unwrap_or_else(|| language.clone())
    };
    let config_dir = world
        .get_resource::<EditorConfigPaths>()
        .and_then(|paths| paths.dir.as_deref());
    let catalogs_changed = runtime::pending_catalog_change(&mirror, config_dir, &language)
        .map_err(|error| language_error(&error, &mirror.tags()))?;
    let changed = language != mirror.language || catalogs_changed;
    world.insert_resource(EditorLanguageRequest {
        language: asked.clone(),
        source: LanguageSource::Agent,
    });
    let generation = if changed {
        mirror.generation + 1
    } else {
        mirror.generation
    };
    let (pseudo, key_display) = (
        language == regia_ui::loc_pseudo::PSEUDO_LOCALE,
        language == regia_ui::loc_pseudo::KEY_LOCALE,
    );
    let persisted = if persist {
        persist_language(world, &asked, &language)?
    } else {
        false
    };
    Ok(json!({
        "language": language,
        "previous": mirror.language,
        "direction": runtime::direction_of(&language).name(),
        "pseudo": pseudo,
        "key_display": key_display,
        "generation": generation,
        "persisted": persisted,
    }))
}

/// Writes `asked` to [`LANGUAGE_PREF`] and saves the preferences file. `Ok(false)` when the editor
/// has no config directory (nothing is saved in this session).
fn persist_language(world: &mut World, asked: &str, language: &str) -> Result<bool, RpcError> {
    let failed = |message: String| {
        let mut err = RpcError::new(INTERNAL_ERROR, PREF_WRITE_FAILED, message, HINT);
        if let Some(Value::Object(data)) = err.data.as_mut() {
            data.insert("language".into(), json!(language));
        }
        err
    };
    crate::editor_prefs::load_prefs(world);
    world
        .get_resource_or_insert_with(EditorPreferences::default)
        .set(LANGUAGE_PREF, &PrefValue::Text(asked.to_owned()))
        .map_err(|e| failed(e.to_string()))?;
    let has_dir = world
        .get_resource::<EditorConfigPaths>()
        .is_some_and(|p| p.dir.is_some());
    if !has_dir {
        return Ok(false);
    }
    crate::editor_prefs::persist_prefs(world);
    let store = world.get_resource::<PrefsStore>().cloned().unwrap_or_default();
    if let Some(reason) = store.read_only {
        return Err(failed(format!("the preferences file is read-only: {reason}")));
    }
    if let Some(error) = store.last_error {
        return Err(failed(format!("the preferences file was not written: {error}")));
    }
    Ok(true)
}

fn get_language(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let mirror = runtime::current_state(world);
    let available: Vec<Value> = mirror
        .available
        .iter()
        .map(|e| {
            json!({
                "tag": e.tag,
                "name": e.name,
                "direction": e.direction,
                "origin": e.origin,
                "coverage_percent": e.coverage_percent,
            })
        })
        .collect();
    let failed: Vec<Value> = mirror
        .failed
        .iter()
        .map(|f| json!({ "tag": f.tag, "error": f.error }))
        .collect();
    Ok(json!({
        "language": mirror.language,
        "direction": mirror.direction,
        "pseudo": mirror.pseudo,
        "key_display": mirror.key_display,
        "generation": mirror.generation,
        "source": mirror.source,
        "rtl_text_supported": false,
        "available": available,
        "failed": failed,
    }))
}

fn l10n_missing_keys(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mirror = runtime::current_state(world);
    let raw = opt_str(params, "language")?
        .unwrap_or(mirror.language.as_str())
        .to_owned();
    let available = selectable(world, &mirror);
    let language = runtime::match_available(&available, &mirror.system_language, &raw)
        .map_err(|e| language_error(&e, &available))?;
    let dir = world
        .get_resource::<EditorConfigPaths>()
        .and_then(|p| p.dir.clone());
    let target = runtime::catalog_text(&language, dir.as_deref())
        .ok_or_else(|| language_error(&LanguageError::Unknown(language.clone()), &available))?;
    let english = runtime::english_text(dir.as_deref());
    let report = runtime::missing_keys(&language, &english, &target, &mirror.unresolved);
    Ok(json!({
        "language": report.language,
        "keys": report.keys,
        "missing": report.missing,
        "stale": report.stale,
        "placeholder_mismatch": report.placeholder_mismatch,
        "duplicates": report.duplicates,
        "unresolved": report.unresolved,
        "unknown": report.unknown,
    }))
}

const LANGUAGE_PARAM: ParamSchema = ParamSchema {
    name: "language",
    kind: "string",
    required: true,
    description: "A loaded language tag or a parent of one (fr-CA picks fr), system, or a test locale (en-XA, en-XD, ar-XB).",
};

/// The editor-language methods (`l10n::methods()`, spec 126 § 12).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.set_language",
                tool: "set_language",
                description: "Switch the editor's interface language live (spec 126 § 12.1): a loaded tag or a \
                    parent of one, system, or a test locale (en-XA accented and longer, en-XD shows keys, ar-XB \
                    right-to-left). The next egui pass draws in it; generation is the value the switch reaches \
                    (poll editor.get_language or wait on EditorLanguageState.generation). persist: true also \
                    writes the preference appearance.language. Never on the undo stack. Refusals: \
                    l10n_bad_language_tag, l10n_unknown_language (data.available), l10n_pref_write_failed \
                    (data.language: the switch was still queued), invalid_params for missing or mistyped parameters.",
                params: &[
                    LANGUAGE_PARAM,
                    ParamSchema {
                        name: "persist",
                        kind: "boolean",
                        required: false,
                        description: "Also write appearance.language to the preferences file (default false).",
                    },
                ],
                result: "{ language, previous, direction, pseudo, key_display, generation, persisted }",
                mutating: true,
                permission: Permission::EditScene,
            },
            set_language as Handler,
        ),
        (
            MethodSchema {
                name: "editor.get_language",
                tool: "get_language",
                description: "The editor's interface language (spec 126 § 12.2): the selected tag, its direction, \
                    the pseudo and key-display switches, the switch generation, what chose it (flag, environment, \
                    settings, os, project or agent), rtl_text_supported (false: egui does not order right-to-left \
                    runs), the selectable languages with their own names, origin (embedded, override, generated) \
                    and coverage, and the catalogs that failed to load.",
                params: &[],
                result: "{ language, direction, pseudo, key_display, generation, source, rtl_text_supported, \
                    available: [{ tag, name, direction, origin, coverage_percent }], failed: [{ tag, error }] }",
                mutating: false,
                permission: Permission::Read,
            },
            get_language as Handler,
        ),
        (
            MethodSchema {
                name: "editor.l10n_missing_keys",
                tool: "l10n_missing_keys",
                description: "Catalog checks for one editor language against English (spec 126 § 12.3): keys with \
                    no message (missing), translations of changed English (stale), $variables that differ \
                    (placeholder_mismatch), keys defined twice (duplicates), keys the running editor used that no \
                    catalog defines (unresolved) and keys English lacks (unknown). Empty lists for en and the test \
                    locales on a correct build. Refusals: l10n_bad_language_tag, l10n_unknown_language.",
                params: &[ParamSchema {
                    name: "language",
                    kind: "string",
                    required: false,
                    description: "The language to check (default: the selected one).",
                }],
                result: "{ language, keys, missing, stale, placeholder_mismatch, duplicates, unresolved, unknown }",
                mutating: false,
                permission: Permission::Read,
            },
            l10n_missing_keys as Handler,
        ),
    ]
}
