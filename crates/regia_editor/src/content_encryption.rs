// SPDX-License-Identifier: MPL-2.0
//! `editor.content_encryption`: which build profiles seal their pak (`[profiles.<name>]
//! encrypt_content`, ADR-13430), whether the project content key is found and from where, and the
//! per-user key file (book `agents/content-encryption.md`).
//!
//! `set` rewrites `Regia.toml` through Project Settings' own load, validation and save, and pushes
//! the write as one undo entry. `generate_key` writes a new key to the per-user configuration
//! directory, outside the project, and is not a document edit (no undo entry). No result, error or
//! log line carries the key; results name the source and the key id only.

use std::path::{Path, PathBuf};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::content_key::{self, ContentKeyError, ResolvedKey};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport_agent::Handler;

/// Where `editor.content_encryption` looks for the per-user key file and the key variables.
/// Absent, it uses `regia_core::user_config::user_config_dir` and the process environment; tests
/// insert one so nothing outside a temporary directory is read or written.
#[derive(Resource, Debug, Clone, Default)]
pub struct ContentKeyLookup {
    /// The per-user configuration directory (`None`: `regia_core::user_config::user_config_dir`).
    pub config_dir: Option<PathBuf>,
    /// Ignore `REGIA_CONTENT_KEY` / `REGIA_CONTENT_KEY_FILE` in the process environment.
    pub ignore_env: bool,
}

impl ContentKeyLookup {
    fn config_dir(&self) -> PathBuf {
        self.config_dir
            .clone()
            .unwrap_or_else(regia_core::user_config::user_config_dir)
    }

    fn resolve(&self, project: &Path, project_id: &str) -> Result<ResolvedKey, ContentKeyError> {
        let env = |name: &str| {
            if self.ignore_env {
                None
            } else {
                regia_core::brand::env_var_os(name)
            }
        };
        content_key::resolve_content_key_with(env, &self.config_dir(), project, project_id)
    }
}

/// The undo entry of one `encrypt_content` change: `Regia.toml`'s exact text before and after.
#[derive(Debug, Clone)]
pub struct ContentEncryptionEdit {
    path: PathBuf,
    before: String,
    after: String,
    profile: String,
    on: bool,
}

impl ContentEncryptionEdit {
    fn write(&self, text: &str) {
        let result = crate::level_io::write_atomic(&self.path, text.as_bytes());
        match result {
            Ok(()) => crate::closure_settings::notify_manifest_write(),
            Err(e) => tracing::warn!(target: "regia_editor", "{}: {e}", self.path.display()),
        }
    }
}

impl crate::command::EditorCommand for ContentEncryptionEdit {
    fn apply(&mut self, _world: &mut World) {
        self.write(&self.after);
    }
    fn revert(&mut self, _world: &mut World) {
        self.write(&self.before);
    }
    fn merge(&mut self, _next: &dyn crate::command::EditorCommand) -> bool {
        false
    }
    fn changes_level_state(&self) -> bool {
        false
    }
    fn touched(&self) -> Vec<crate::command::CommandTouch> {
        vec![crate::command::CommandTouch::asset(
            self.path
                .file_name()
                .map_or_else(|| "Regia.toml".into(), |n| n.to_string_lossy().into_owned()),
            Some(format!("profiles.{}.encrypt_content", self.profile)),
        )]
    }
    fn description(&self) -> String {
        if self.on {
            crate::tr!(
                "ed-content-encryption-enable-profile",
                "Enable content encryption for profile { $profile }",
                profile = self.profile
            )
        } else {
            crate::tr!(
                "ed-content-encryption-disable-profile",
                "Disable content encryption for profile { $profile }",
                profile = self.profile
            )
        }
    }
}

fn err(code: &'static str, message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        code,
        message.into(),
        "See book/agents/content-encryption.md",
    )
}

fn key_err(e: &ContentKeyError) -> RpcError {
    err(e.code(), e.to_string())
}

/// The project directory and its `Regia.toml` table.
fn project(world: &World) -> Result<(PathBuf, toml::Table), RpcError> {
    let root = crate::chunks_panel::project_root(world)
        .ok_or_else(|| err("content_encryption_no_project", "no project is open"))?;
    let path = crate::project_settings::manifest_path(&root);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        err(
            "content_encryption_no_project",
            format!("{}: {e}", path.display()),
        )
    })?;
    let table: toml::Table = text.parse().map_err(|e| {
        err(
            "content_encryption_bad_manifest",
            format!("{}: {e}", path.display()),
        )
    })?;
    Ok((root, table))
}

fn project_id(table: &toml::Table) -> Result<String, RpcError> {
    let id = table
        .get("project")
        .and_then(|p| p.get("id"))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            err(
                "content_encryption_bad_manifest",
                "Regia.toml must set a non-empty [project] id",
            )
        })?;
    Ok(id.to_owned())
}

/// `[{ name, encrypt_content, server }]` for every `[profiles.<name>]`, sorted by name.
fn profile_rows(table: &toml::Table) -> Vec<Value> {
    let Some(profiles) = table.get("profiles").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    profiles
        .iter()
        .filter_map(|(name, value)| {
            let profile = value.as_table()?;
            Some(json!({
                "name": name,
                "encrypt_content": profile.get("encrypt_content").and_then(toml::Value::as_bool).unwrap_or(false),
                "server": profile.get("target").and_then(toml::Value::as_str) == Some("server"),
            }))
        })
        .collect()
}

/// The key half of the status: where the key comes from and its id, or why there is none.
fn key_json(lookup: &ContentKeyLookup, root: &Path, id: &str) -> Value {
    let user_file = content_key::user_key_path(&lookup.config_dir(), id);
    match lookup.resolve(root, id) {
        Ok(found) => json!({
            "found": true,
            "source": found.source.label(),
            "path": found.source.path(),
            "key_id": found.key.key_id_hex(),
            "user_file": user_file,
            "error_code": null,
            "error": null,
        }),
        Err(e) => json!({
            "found": false,
            "source": null,
            "path": null,
            "key_id": null,
            "user_file": user_file,
            "error_code": e.code(),
            "error": e.to_string(),
        }),
    }
}

fn status(world: &World) -> Result<Value, RpcError> {
    let (root, table) = project(world)?;
    let lookup = world
        .get_resource::<ContentKeyLookup>()
        .cloned()
        .unwrap_or_default();
    let id = project_id(&table)?;
    Ok(json!({
        "project_id": id,
        "profiles": profile_rows(&table),
        "key": key_json(&lookup, &root, &id),
        "note": "A key built into a game deters casual extraction of its paks; it is not copy protection.",
    }))
}

fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let profile = match params.get("profile") {
        Some(Value::String(name)) if !name.is_empty() => name.clone(),
        _ => {
            return Err(err(
                "content_encryption_bad_params",
                "profile must be a profile name",
            ));
        }
    };
    let on = params
        .get("on")
        .and_then(Value::as_bool)
        .ok_or_else(|| err("content_encryption_bad_params", "on must be boolean"))?;
    let (root, table) = project(world)?;
    let id = project_id(&table)?;
    let exists = table
        .get("profiles")
        .and_then(toml::Value::as_table)
        .and_then(|p| p.get(&profile))
        .is_some_and(toml::Value::is_table);
    if !exists {
        return Err(err(
            "content_encryption_unknown_profile",
            format!("Regia.toml has no [profiles.{profile}]"),
        ));
    }
    let mut settings = crate::project_settings::ProjectSettingsState::default();
    settings
        .load(&root)
        .map_err(|e| err("content_encryption_bad_manifest", e))?;
    let entry = settings
        .manifest_mut()
        .and_then(|t| t.get_mut("profiles"))
        .and_then(toml::Value::as_table_mut)
        .and_then(|p| p.get_mut(&profile))
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| {
            err(
                "content_encryption_unknown_profile",
                format!("no [profiles.{profile}]"),
            )
        })?;
    let was = entry
        .get("encrypt_content")
        .and_then(toml::Value::as_bool)
        .unwrap_or(false);
    if on {
        entry.insert("encrypt_content".into(), toml::Value::Boolean(true));
    } else {
        // Off is the default: the key is removed rather than written as `false`.
        entry.remove("encrypt_content");
    }
    let mut result = json!({ "profile": profile, "encrypt_content": on, "changed": was != on });
    if was != on {
        let path = crate::project_settings::manifest_path(&root);
        let before = std::fs::read_to_string(&path)
            .map_err(|e| err("content_encryption_bad_manifest", e.to_string()))?;
        settings
            .save(&root)
            .map_err(|e| err("content_encryption_bad_manifest", e))?;
        crate::closure_settings::notify_manifest_write();
        let after = toml::to_string_pretty(settings.manifest().ok_or_else(|| {
            err(
                "content_encryption_bad_manifest",
                "the saved manifest is unavailable",
            )
        })?)
        .map_err(|e| err("content_encryption_bad_manifest", e.to_string()))?;
        crate::closure_settings::push_command_undo(
            world,
            Box::new(ContentEncryptionEdit {
                path,
                before,
                after,
                profile: profile.clone(),
                on,
            }),
        );
    }
    if on {
        // Turning it on does not need the key yet; the package build refuses without one.
        let lookup = world
            .get_resource::<ContentKeyLookup>()
            .cloned()
            .unwrap_or_default();
        result["key"] = key_json(&lookup, &root, &id);
    }
    Ok(result)
}

fn generate_key(world: &World) -> Result<Value, RpcError> {
    let (root, table) = project(world)?;
    let lookup = world
        .get_resource::<ContentKeyLookup>()
        .cloned()
        .unwrap_or_default();
    let id = project_id(&table)?;
    let made = content_key::generate_user_key(&lookup.config_dir(), &root, &id).map_err(|e| key_err(&e))?;
    Ok(json!({
        "path": made.source.path(),
        "key_id": made.key.key_id_hex(),
        "note": "Back this file up outside the project: paks sealed with this key open only with it.",
    }))
}

/// `editor.content_encryption { op?: status | set | generate_key, profile?, on? }`.
fn content_encryption(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = match params.get("op") {
        None => "status",
        Some(Value::String(op)) => op.as_str(),
        _ => return Err(err("content_encryption_bad_params", "op must be a string")),
    };
    match op {
        "status" => status(world),
        "set" => set(world, params),
        "generate_key" => generate_key(world),
        _ => Err(err(
            "content_encryption_bad_params",
            "op is status, set or generate_key",
        )),
    }
}

/// The content encryption route and schema.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.content_encryption",
            tool: "content_encryption",
            description: "Build-profile pak encryption (ADR-13430). status (default) lists [profiles.<name>] with encrypt_content and whether the project content key is found (source env, env_file or user_file, and its key_id; never the key). set { profile, on } turns encrypt_content on or off in Regia.toml as one undo entry. generate_key writes a new random key to the per-user key file outside the project (never replaced). A key built into a game deters casual extraction; it is not copy protection. Errors: content_encryption_no_project, content_encryption_bad_manifest, content_encryption_bad_params, content_encryption_unknown_profile, content_encryption_no_key, content_encryption_bad_key, content_encryption_key_in_project, content_encryption_key_unreadable, content_encryption_key_exists.",
            params: &[
                ParamSchema {
                    name: "op",
                    kind: "string",
                    required: false,
                    description: "status (default), set or generate_key.",
                },
                ParamSchema {
                    name: "profile",
                    kind: "string",
                    required: false,
                    description: "For set: the [profiles.<name>] to change.",
                },
                ParamSchema {
                    name: "on",
                    kind: "boolean",
                    required: false,
                    description: "For set: seal this profile's pak (true) or ship it in the clear (false, the default).",
                },
            ],
            result: "status: { project_id, profiles: [{ name, encrypt_content, server }], key: { found, source, path, key_id, user_file, error_code, error }, note }; set: { profile, encrypt_content, changed, key? }; generate_key: { path, key_id, note }",
            mutating: true,
            permission: Permission::EditScene,
        },
        content_encryption as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "[project]\nname = \"Sealed\"\nid = \"com.example.sealed\"\n\n\
        [profiles.demo]\nentry_levels = [\"levels/main.level.ron\"]\n\n\
        [profiles.srv]\nentry_levels = [\"levels/main.level.ron\"]\ntarget = \"server\"\n";

    fn world_with(tag: &str) -> (World, PathBuf, PathBuf) {
        let base = regia_test_utils::unique_temp_dir(tag);
        let root = base.join("project");
        let config = base.join("config");
        std::fs::create_dir_all(&root).expect("project");
        std::fs::write(root.join("Regia.toml"), MANIFEST).expect("manifest");
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(crate::command::UndoStack::new());
        world.insert_resource(ContentKeyLookup {
            config_dir: Some(config.clone()),
            ignore_env: true,
        });
        (world, root, config)
    }

    fn code(e: &RpcError) -> Option<String> {
        e.data
            .as_ref()
            .and_then(|d| d["code"].as_str())
            .map(str::to_owned)
    }

    fn encrypt_flag(root: &Path) -> Option<bool> {
        let table: toml::Table = std::fs::read_to_string(root.join("Regia.toml"))
            .expect("read")
            .parse()
            .expect("toml");
        table["profiles"]["demo"]
            .get("encrypt_content")
            .and_then(toml::Value::as_bool)
    }

    #[test]
    fn content_encryption_registered_agent_method_round_trips() {
        let (mut world, root, _) = world_with("content_encryption_protocol");
        world.init_resource::<regia_app::prelude::Time>();
        crate::agent_ext::install(&mut world);
        let call = |world: &mut World, params| match regia_agent::call_local(
            world,
            "editor.content_encryption",
            params,
            None,
        ) {
            regia_agent::LocalReply::Done(result) => result,
            regia_agent::LocalReply::Pending(_) => panic!("content encryption answers immediately"),
        };
        let initial = call(&mut world, json!({"op":"status"})).expect("status");
        assert_eq!(initial["profiles"][0]["encrypt_content"], false);
        call(&mut world, json!({"op":"set","profile":"demo","on":true})).expect("set");
        let enabled = call(&mut world, json!({"op":"status"})).expect("status");
        assert_eq!(enabled["profiles"][0]["encrypt_content"], true);
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(encrypt_flag(&root), None);
        world
            .resource_mut::<regia_agent::AgentPermissions>()
            .config
            .read_only = true;
        let denied = call(&mut world, json!({"op":"set","profile":"demo","on":true}))
            .expect_err("read-only profile rejects editing");
        assert_eq!(code(&denied).as_deref(), Some("F0012"));
        assert_eq!(encrypt_flag(&root), None);
    }

    #[test]
    fn content_encryption_undo_labels_include_the_profile() {
        use crate::command::EditorCommand as _;
        for on in [false, true] {
            let edit = ContentEncryptionEdit {
                path: PathBuf::new(),
                before: String::new(),
                after: String::new(),
                profile: "demo".to_owned(),
                on,
            };
            let label = edit.description();
            assert!(
                label.contains("demo"),
                "undo label must resolve its profile: {label}"
            );
            assert!(
                !label.contains('{'),
                "undo label must contain no unresolved placeholder: {label}"
            );
        }
    }

    #[test]
    fn content_encryption_set_is_one_undo_entry() {
        let (mut world, root, _) = world_with("content_encryption_undo");
        let before = std::fs::read_to_string(root.join("Regia.toml")).expect("original manifest");
        let out =
            content_encryption(&mut world, &json!({"op":"set","profile":"demo","on":true})).expect("set");
        assert_eq!(out["changed"], true);
        assert_eq!(out["key"]["found"], false, "{out}");
        assert_eq!(out["key"]["error_code"], "content_encryption_no_key");
        assert_eq!(encrypt_flag(&root), Some(true));
        let after = std::fs::read_to_string(root.join("Regia.toml")).expect("saved manifest");
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 1);

        // The same value again is not a new entry.
        let out =
            content_encryption(&mut world, &json!({"op":"set","profile":"demo","on":true})).expect("again");
        assert_eq!(out["changed"], false);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 1);

        assert!(crate::command::undo_world(&mut world));
        assert_eq!(encrypt_flag(&root), None, "undo restores the file");
        assert_eq!(
            std::fs::read_to_string(root.join("Regia.toml")).expect("undo manifest"),
            before
        );
        assert!(crate::command::redo_world(&mut world));
        assert_eq!(encrypt_flag(&root), Some(true));
        assert_eq!(
            std::fs::read_to_string(root.join("Regia.toml")).expect("redo manifest"),
            after
        );

        let out =
            content_encryption(&mut world, &json!({"op":"set","profile":"demo","on":false})).expect("off");
        assert_eq!(out["changed"], true);
        assert_eq!(encrypt_flag(&root), None, "off removes the key");
    }

    #[test]
    fn content_encryption_status_reports_the_key_id_never_the_key() {
        let (mut world, root, config) = world_with("content_encryption_status");
        let status = content_encryption(&mut world, &json!({})).expect("status");
        assert_eq!(status["project_id"], "com.example.sealed");
        assert_eq!(status["profiles"][0]["name"], "demo");
        assert_eq!(status["profiles"][0]["encrypt_content"], false);
        assert_eq!(status["profiles"][1]["server"], true);
        assert_eq!(status["key"]["found"], false);
        assert!(
            status["note"]
                .as_str()
                .expect("note")
                .contains("not copy protection")
        );

        let made = content_encryption(&mut world, &json!({"op":"generate_key"})).expect("generate");
        let path = PathBuf::from(made["path"].as_str().expect("path"));
        assert!(
            path.starts_with(&config),
            "the key is written outside the project"
        );
        assert!(!path.starts_with(&root));
        let key_line = std::fs::read_to_string(&path)
            .expect("read")
            .lines()
            .find(|l| !l.starts_with('#'))
            .expect("key line")
            .to_owned();

        let status = content_encryption(&mut world, &json!({"op":"status"})).expect("status");
        assert_eq!(status["key"]["found"], true);
        assert_eq!(status["key"]["source"], "user_file");
        assert_eq!(status["key"]["key_id"], made["key_id"]);
        for text in [status.to_string(), made.to_string()] {
            assert!(!text.contains(&key_line), "a result carries the key: {text}");
        }
        // Nothing under the project holds the key.
        for entry in walk(&root) {
            let bytes = std::fs::read(&entry).expect("read");
            assert!(
                !String::from_utf8_lossy(&bytes).contains(&key_line),
                "{} holds the key",
                entry.display()
            );
        }

        let again = content_encryption(&mut world, &json!({"op":"generate_key"})).expect_err("exists");
        assert_eq!(code(&again).as_deref(), Some("content_encryption_key_exists"));
    }

    #[test]
    fn content_encryption_refuses_bad_requests_with_codes() {
        let (mut world, _, _) = world_with("content_encryption_errors");
        for (params, want) in [
            (
                json!({"op":"set","profile":"nope","on":true}),
                "content_encryption_unknown_profile",
            ),
            (
                json!({"op":"set","profile":"demo"}),
                "content_encryption_bad_params",
            ),
            (json!({"op":"set","on":true}), "content_encryption_bad_params"),
            (json!({"op":"explode"}), "content_encryption_bad_params"),
            (json!({"op":3}), "content_encryption_bad_params"),
        ] {
            let e = content_encryption(&mut world, &params).expect_err("refused");
            assert_eq!(code(&e).as_deref(), Some(want), "{params}");
        }
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 0);
        let mut empty = World::new();
        let e = content_encryption(&mut empty, &json!({})).expect_err("no project");
        assert_eq!(code(&e).as_deref(), Some("content_encryption_no_project"));
    }

    #[test]
    fn content_encryption_refuses_empty_or_missing_project_id() {
        for manifest in [
            "[project]\nname = \"NoId\"\n\n[profiles.demo]\nentry_levels = [\"levels/main.level.ron\"]\n",
            "[project]\nname = \"EmptyId\"\nid = \"\"\n\n[profiles.demo]\nentry_levels = [\"levels/main.level.ron\"]\n",
            "[project]\nname = \"SpaceId\"\nid = \"   \"\n\n[profiles.demo]\nentry_levels = [\"levels/main.level.ron\"]\n",
        ] {
            let (mut world, root, config) = world_with("content_encryption_empty_id");
            std::fs::write(root.join("Regia.toml"), manifest).expect("manifest");
            for params in [
                json!({"op":"status"}),
                json!({"op":"generate_key"}),
                json!({"op":"set","profile":"demo","on":true}),
            ] {
                let err = content_encryption(&mut world, &params)
                    .expect_err("empty or missing [project] id must be refused");
                assert_eq!(
                    code(&err).as_deref(),
                    Some("content_encryption_bad_manifest"),
                    "{params}: {err:?}"
                );
            }
            assert!(
                !config.join("content-keys").join("_.key").exists(),
                "must never create shared _.key"
            );
        }
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    out.push(path);
                }
            }
        }
        out
    }
}
