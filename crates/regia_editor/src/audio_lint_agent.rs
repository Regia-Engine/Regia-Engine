// SPDX-License-Identifier: MPL-2.0
//! Sound delivery lint over the agent protocol (ADR-8548).
//!
//! `asset.audio_lint` measures one source and returns the report. `asset.audio_lint_apply`
//! writes the settings preview into the `.meta`, or a replacement `loudness.toml`, and does
//! not rewrite PCM or cook.

use std::path::Path;

use regia_agent::extension::AgentHandler;
use regia_agent::protocol::RpcError;
use regia_agent::req_path;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::audio_cook::{self, LOUDNESS_CONFIG_FILE};
use regia_asset_pipeline::audio_lint::{self, AudioLintInput, MeterEvidence};
use regia_ecs::prelude::*;
use serde_json::{Map, Value, json};

const HINT: &str = "see book/agents/content-lint.md";

/// Schemas and handlers installed by the editor.
#[must_use]
pub fn methods() -> [(MethodSchema, AgentHandler); 2] {
    const LINT_PARAMS: &[ParamSchema] = &[
        ParamSchema {
            name: "path",
            kind: "string",
            required: true,
            description: "Project-relative sound path, including the assets/ prefix.",
        },
        ParamSchema {
            name: "strict",
            kind: "boolean",
            required: false,
            description: "When true, a malformed loudness.toml does not receive fallback gain.",
        },
    ];
    const APPLY_PARAMS: &[ParamSchema] = &[
        ParamSchema {
            name: "path",
            kind: "string",
            required: false,
            description: "Project-relative sound path. Required when scope is asset or omitted.",
        },
        ParamSchema {
            name: "scope",
            kind: "string",
            required: false,
            description: "asset writes the .meta settings preview. project writes loudness.toml. Omitted means asset.",
        },
        ParamSchema {
            name: "strict",
            kind: "boolean",
            required: false,
            description: "Passed to the asset measurement. It does not change which file is written.",
        },
        ParamSchema {
            name: "loudness_toml",
            kind: "string",
            required: false,
            description: "Replacement loudness.toml text for scope project. Refused when it would not be an accepted policy.",
        },
    ];
    [
        (
            MethodSchema {
                name: "asset.audio_lint",
                tool: "asset_audio_lint",
                description: "Measures one sound against the project delivery policy. Does not write. Errors: audio_lint_params, audio_lint_io, path_outside_project.",
                params: LINT_PARAMS,
                result: "{ok, clean, strict_clean, accepted, used_fallback, findings, states, effective, units, work, preview}",
                mutating: false,
                permission: Permission::Read,
            },
            lint,
        ),
        (
            MethodSchema {
                name: "asset.audio_lint_apply",
                tool: "asset_audio_lint_apply",
                description: "Writes the settings preview into the .meta, or a parsed loudness.toml. Does not rewrite PCM and does not cook. Errors: audio_lint_params, audio_lint_io, audio_invalid_policy, path_outside_project. Read-only sessions are denied (F0012).",
                params: APPLY_PARAMS,
                result: "{ok, applied, scope, writes_media, path?, settings?, reimport?}",
                mutating: true,
                permission: Permission::Assets,
            },
            apply,
        ),
    ]
}

fn error(reason: &str, message: impl Into<String>) -> RpcError {
    let mut rpc = RpcError::invalid_params(message);
    if let Some(Value::Object(data)) = rpc.data.as_mut() {
        data.insert("reason".into(), json!(reason));
        data.insert("hint".into(), json!(HINT));
    }
    rpc
}

fn object(params: &Value) -> Result<&Map<String, Value>, RpcError> {
    params
        .as_object()
        .ok_or_else(|| error("audio_lint_params", "expected an object"))
}

fn reject_unknown(fields: &Map<String, Value>, allowed: &[&str]) -> Result<(), RpcError> {
    if let Some(key) = fields.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(error("audio_lint_params", format!("unknown parameter `{key}`")));
    }
    Ok(())
}

fn optional_string(fields: &Map<String, Value>, key: &str) -> Result<Option<String>, RpcError> {
    match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => Ok(Some(text.clone())),
        Some(Value::String(_)) => Err(error("audio_lint_params", format!("`{key}` is empty"))),
        Some(_) => Err(error("audio_lint_params", format!("`{key}` must be a string"))),
    }
}

fn optional_bool(fields: &Map<String, Value>, key: &str) -> Result<bool, RpcError> {
    match fields.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(value)) => Ok(*value),
        Some(_) => Err(error("audio_lint_params", format!("`{key}` must be a boolean"))),
    }
}

fn lint(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let fields = object(params)?;
    reject_unknown(fields, &["path", "strict"])?;
    let path =
        optional_string(fields, "path")?.ok_or_else(|| error("audio_lint_params", "`path` is required"))?;
    let strict = optional_bool(fields, "strict")?;
    let (report, _settings) = measure(world, &path, strict)?;
    Ok(stamp(report.to_value(), &[("ok", json!(true))]))
}

fn apply(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let fields = object(params)?;
    reject_unknown(fields, &["path", "scope", "strict", "loudness_toml"])?;
    let scope = optional_string(fields, "scope")?.unwrap_or_else(|| "asset".to_string());
    let strict = optional_bool(fields, "strict")?;
    match scope.as_str() {
        "asset" => apply_asset(world, fields, strict),
        "project" => {
            if fields.contains_key("path") {
                return Err(error(
                    "audio_lint_params",
                    "`path` applies to scope asset, not project",
                ));
            }
            apply_project(world, optional_string(fields, "loudness_toml")?)
        }
        _ => Err(error("audio_lint_params", "`scope` must be asset or project")),
    }
}

fn apply_asset(world: &mut World, fields: &Map<String, Value>, strict: bool) -> Result<Value, RpcError> {
    let path =
        optional_string(fields, "path")?.ok_or_else(|| error("audio_lint_params", "`path` is required"))?;
    if fields.contains_key("loudness_toml") {
        return Err(error(
            "audio_lint_params",
            "`loudness_toml` applies to scope project",
        ));
    }
    let (report, _settings) = measure(world, &path, strict)?;
    let root = crate::agent_ext::agent_root(world);
    // An empty preview means no finding flagged this sound's settings: the plan only checks the
    // path and the `.meta` (`asset_not_imported`), and the sidecar is never rewritten.
    let flagged = !report.preview.settings_ron.is_empty();
    let (applied, settings) = if flagged {
        let plan =
            crate::asset_ops_agent::plan_import_settings(&root, &path, Some(&report.preview.settings_ron))?;
        let applied = plan.new_meta != plan.old_meta;
        if applied {
            crate::atomic_write::write_atomic(&plan.meta_path, &plan.new_meta)
                .map_err(|err| error("audio_lint_io", err))?;
        }
        (applied, plan.settings)
    } else {
        let plan = crate::asset_ops_agent::plan_import_settings(&root, &path, None)?;
        let current = regia_asset::MetaSidecar::from_ron(&plan.old_meta)
            .ok()
            .and_then(|meta| meta.settings);
        (false, current)
    };
    Ok(stamp(
        report.to_value(),
        &[
            ("ok", json!(true)),
            ("applied", json!(applied)),
            ("flagged", json!(flagged)),
            ("scope", json!("asset")),
            ("writes_media", json!(false)),
            ("settings", json!(settings)),
            ("reimport", json!("editor.reimport")),
        ],
    ))
}

fn apply_project(world: &mut World, replacement: Option<String>) -> Result<Value, RpcError> {
    let root = crate::agent_ext::agent_root(world);
    let text = if let Some(text) = replacement {
        if let Some(problem) = audio_cook::delivery_text_problem(&text) {
            return Err(error("audio_invalid_policy", problem));
        }
        text
    } else {
        let file = audio_cook::load_delivery_file(&root);
        if file.accepted() {
            return Ok(json!({
                "ok": true,
                "applied": false,
                "scope": "project",
                "writes_media": false,
                "path": LOUDNESS_CONFIG_FILE,
            }));
        }
        audio_cook::default_delivery_toml()
    };
    let path = root.join(LOUDNESS_CONFIG_FILE);
    req_path::check_derived(&root, "path", &path)?;
    crate::atomic_write::write_atomic(&path, text.as_bytes()).map_err(|err| error("audio_lint_io", err))?;
    Ok(json!({
        "ok": true,
        "applied": true,
        "scope": "project",
        "writes_media": false,
        "path": LOUDNESS_CONFIG_FILE,
    }))
}

fn measure(
    world: &World,
    path: &str,
    strict: bool,
) -> Result<(regia_asset_pipeline::audio_lint::AudioLintReport, Option<String>), RpcError> {
    let root = crate::agent_ext::agent_root(world);
    let full = req_path::project_path_in(&root, "path", path)?;
    if !full.is_file() {
        return Err(error("audio_lint_io", format!("{path} is not a file")));
    }
    let bytes = regia_agent::confined_fs::read(&full)
        .map_err(|err| error("audio_lint_io", format!("cannot read {path}: {err}")))?;
    let settings = read_settings(&root, &full)?;
    let mut meter = MeterEvidence::default();
    let report = audio_lint::lint_sound(
        &AudioLintInput {
            path,
            bytes: &bytes,
            settings_text: settings.as_deref(),
            project_root: &root,
            strict,
        },
        &mut meter,
    );
    Ok((report, settings))
}

fn read_settings(root: &Path, source: &Path) -> Result<Option<String>, RpcError> {
    let meta_path = regia_asset::meta_path_for(source);
    req_path::check_derived(root, "path", &meta_path)?;
    if !meta_path.is_file() {
        return Ok(None);
    }
    let bytes = regia_agent::confined_fs::read(&meta_path).map_err(|err| {
        error(
            "audio_lint_io",
            format!("cannot read {}: {err}", meta_path.display()),
        )
    })?;
    let meta = regia_asset::MetaSidecar::from_ron(&bytes)
        .map_err(|err| error("audio_lint_io", format!("{}: {err}", meta_path.display())))?;
    Ok(meta.settings)
}

fn stamp(report: Value, fields: &[(&str, Value)]) -> Value {
    let mut value = report;
    if let Some(object) = value.as_object_mut() {
        for (key, field) in fields {
            object.insert((*key).to_string(), field.clone());
        }
    }
    value
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::path::PathBuf;

    use super::*;

    fn world_of(agent: &Path, open: Option<&Path>) -> World {
        let mut world = World::new();
        world.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(agent.to_path_buf()),
        });
        world.insert_resource(crate::agent_ext::EditorProject {
            root: open.map(Path::to_path_buf),
        });
        world
    }

    #[test]
    fn the_lint_reads_and_writes_the_open_project() {
        let agent = regia_test_utils::unique_temp_dir("audio-lint-agent-root");
        let open = regia_test_utils::unique_temp_dir("audio-lint-open-root");
        let mut world = world_of(&agent, Some(&open));
        std::fs::create_dir_all(open.join("assets")).expect("assets");
        std::fs::write(open.join("assets/tone.wav"), b"not a sound").expect("sound");
        let applied = apply_project(&mut world, Some(audio_cook::default_delivery_toml())).expect("applied");
        assert_eq!(applied["applied"], json!(true));
        assert!(open.join(LOUDNESS_CONFIG_FILE).is_file());
        assert!(!agent.join(LOUDNESS_CONFIG_FILE).exists());
        measure(&world, "assets/tone.wav", false).expect("the open project's sound");
        let _ = std::fs::remove_dir_all(&agent);
        let _ = std::fs::remove_dir_all(&open);
    }

    /// The sidecar and the project's loudness file are derived paths: a link that leads out of
    /// the project is refused, not read.
    #[cfg(unix)]
    #[test]
    fn derived_files_that_lead_out_of_the_project_are_refused() {
        let root = regia_test_utils::unique_temp_dir("audio-lint-link");
        let outside = regia_test_utils::unique_temp_dir("audio-lint-link-outside");
        std::fs::create_dir_all(root.join("assets")).expect("assets");
        std::fs::write(root.join("assets/tone.wav"), b"not a sound").expect("sound");
        for name in ["outside.meta", "outside.toml"] {
            std::fs::write(outside.join(name), "not a file of this project").expect("outside");
        }
        let link = std::os::unix::fs::symlink::<PathBuf, PathBuf>;
        link(outside.join("outside.meta"), root.join("assets/tone.wav.meta")).expect("link");
        link(outside.join("outside.toml"), root.join(LOUDNESS_CONFIG_FILE)).expect("link");
        let mut world = world_of(&root, None);
        let reason = |e: RpcError| e.data.and_then(|d| d["reason"].as_str().map(str::to_owned));
        let error = measure(&world, "assets/tone.wav", false).expect_err("meta link");
        assert_eq!(reason(error).as_deref(), Some("path_outside_project"));
        let error = apply_project(&mut world, None).expect_err("loudness link");
        assert_eq!(reason(error).as_deref(), Some("path_outside_project"));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }
}
