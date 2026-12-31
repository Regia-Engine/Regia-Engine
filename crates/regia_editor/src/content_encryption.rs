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
use regia_core::user_config::UserConfigError;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::project_settings::ProjectSettingsState;
use crate::viewport_agent::Handler;

/// Where `editor.content_encryption` looks for the per-user key file and the key variables.
/// Absent, it uses `regia_core::user_config::resolve_user_config_dir` and the process environment; tests
/// insert one so nothing outside a temporary directory is read or written.
#[derive(Resource, Debug, Clone, Default)]
pub struct ContentKeyLookup {
    /// The per-user configuration directory (`None`: `regia_core::user_config::resolve_user_config_dir`).
    pub config_dir: Option<PathBuf>,
    /// Ignore `REGIA_CONTENT_KEY` / `REGIA_CONTENT_KEY_FILE` in the process environment.
    pub ignore_env: bool,
}

impl ContentKeyLookup {
    fn config_dir(&self) -> Result<PathBuf, UserConfigError> {
        self.config_dir
            .clone()
            .map_or_else(regia_core::user_config::resolve_user_config_dir, Ok)
    }

    fn resolve(&self, project: &Path, project_id: &str) -> Result<ResolvedKey, ContentKeyError> {
        let env = |name: &str| {
            if self.ignore_env {
                None
            } else {
                regia_core::brand::env_var_os(name)
            }
        };
        content_key::resolve_content_key_in(env, self.config_dir(), project, project_id)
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

/// One build profile row from `[profiles.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ProfileRow {
    name: String,
    encrypt_content: bool,
    server: bool,
}

/// Every `[profiles.<name>]` table in `table`, sorted by name.
fn profile_list(table: &toml::Table) -> Vec<ProfileRow> {
    let Some(profiles) = table.get("profiles").and_then(toml::Value::as_table) else {
        return Vec::new();
    };
    profiles
        .iter()
        .filter_map(|(name, value)| {
            let profile = value.as_table()?;
            Some(ProfileRow {
                name: name.clone(),
                encrypt_content: profile
                    .get("encrypt_content")
                    .and_then(toml::Value::as_bool)
                    .unwrap_or(false),
                server: profile.get("target").and_then(toml::Value::as_str) == Some("server"),
            })
        })
        .collect()
}

/// `[{ name, encrypt_content, server }]` for every `[profiles.<name>]`, sorted by name.
fn profile_rows(table: &toml::Table) -> Vec<Value> {
    profile_list(table)
        .into_iter()
        .map(|row| {
            json!({
                "name": row.name,
                "encrypt_content": row.encrypt_content,
                "server": row.server,
            })
        })
        .collect()
}

/// Where the resolved project content key came from (without carrying key bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeySourceKind {
    Env,
    EnvFile,
    UserFile,
}

impl KeySourceKind {
    fn from_source(source: &content_key::KeySource) -> Self {
        match source {
            content_key::KeySource::Env => Self::Env,
            content_key::KeySource::EnvFile(_) => Self::EnvFile,
            content_key::KeySource::UserFile(_) => Self::UserFile,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Env => "env",
            Self::EnvFile => "env_file",
            Self::UserFile => "user_file",
        }
    }

    fn display_label(self) -> String {
        match self {
            Self::Env => crate::tr!(
                "ed-content-encryption-source-env",
                "Environment variable (REGIA_CONTENT_KEY)"
            ),
            Self::EnvFile => crate::tr!(
                "ed-content-encryption-source-env-file",
                "Key file variable (REGIA_CONTENT_KEY_FILE)"
            ),
            Self::UserFile => crate::tr!("ed-content-encryption-source-user-file", "Per-user key file"),
        }
    }
}

/// Key status for UI and protocol reporting: names only the source, path and key id, never the key.
#[derive(Debug, Clone, PartialEq, Eq)]
struct KeyStatusSnapshot {
    found: bool,
    source: Option<KeySourceKind>,
    path: Option<PathBuf>,
    key_id: Option<String>,
    /// `None` when there is no per-user settings directory.
    user_file: Option<PathBuf>,
    user_file_exists: bool,
    error_code: Option<&'static str>,
    error_message: Option<String>,
}

impl KeyStatusSnapshot {
    fn resolve(lookup: &ContentKeyLookup, root: &Path, id: &str) -> Self {
        let user_file = lookup
            .config_dir()
            .ok()
            .map(|dir| content_key::user_key_path(&dir, id));
        let user_file_exists = user_file.as_ref().is_some_and(|file| file.exists());
        match lookup.resolve(root, id) {
            Ok(found) => Self {
                found: true,
                source: Some(KeySourceKind::from_source(&found.source)),
                path: found.source.path().map(Path::to_path_buf),
                key_id: Some(found.key.key_id_hex()),
                user_file,
                user_file_exists,
                error_code: None,
                error_message: None,
            },
            Err(e) => Self {
                found: false,
                source: None,
                path: None,
                key_id: None,
                user_file,
                user_file_exists,
                error_code: Some(e.code()),
                error_message: Some(e.to_string()),
            },
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "found": self.found,
            "source": self.source.map(KeySourceKind::label),
            "path": self.path,
            "key_id": self.key_id,
            "user_file": self.user_file,
            "error_code": self.error_code,
            "error": self.error_message,
        })
    }
}

/// The key half of the status: where the key comes from and its id, or why there is none.
fn key_json(lookup: &ContentKeyLookup, root: &Path, id: &str) -> Value {
    KeyStatusSnapshot::resolve(lookup, root, id).to_json()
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

/// Applies one `[profiles.<profile>] encrypt_content` edit atomically and pushes it onto the global
/// undo stack. Shared by `editor.content_encryption` and the Project Settings UI.
fn apply_profile_encrypt(
    world: &mut World,
    root: &Path,
    id: &str,
    profile: &str,
    on: bool,
    panel_state: Option<&mut ProjectSettingsState>,
) -> Result<Value, RpcError> {
    let mut settings = ProjectSettingsState::default();
    settings
        .load(root)
        .map_err(|e| err("content_encryption_bad_manifest", e))?;
    let entry = settings
        .manifest_mut()
        .and_then(|t| t.get_mut("profiles"))
        .and_then(toml::Value::as_table_mut)
        .and_then(|p| p.get_mut(profile))
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| {
            err(
                "content_encryption_unknown_profile",
                format!("Regia.toml has no [profiles.{profile}]"),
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
        let path = crate::project_settings::manifest_path(root);
        let before = std::fs::read_to_string(&path)
            .map_err(|e| err("content_encryption_bad_manifest", e.to_string()))?;
        settings
            .save(root)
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
                profile: profile.to_owned(),
                on,
            }),
        );
        if let Some(panel) = panel_state {
            if !panel.is_dirty() {
                let _ = panel.load(root);
            } else if let Some(panel_entry) = panel
                .manifest_mut()
                .and_then(|t| t.get_mut("profiles"))
                .and_then(toml::Value::as_table_mut)
                .and_then(|p| p.get_mut(profile))
                .and_then(toml::Value::as_table_mut)
            {
                // Keep any unrelated unsaved Project Settings edits while keeping this flag in sync.
                if on {
                    panel_entry.insert("encrypt_content".into(), toml::Value::Boolean(true));
                } else {
                    panel_entry.remove("encrypt_content");
                }
            }
        }
    }
    if on {
        // Turning it on does not need the key yet; the package build refuses without one.
        let lookup = world
            .get_resource::<ContentKeyLookup>()
            .cloned()
            .unwrap_or_default();
        result["key"] = key_json(&lookup, root, id);
    }
    Ok(result)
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
    apply_profile_encrypt(world, &root, &id, &profile, on, None)
}

/// Generated key location and identifier (never the secret key).
struct GeneratedKeyInfo {
    path: Option<PathBuf>,
    key_id: String,
}

fn generate_project_key(world: &World, root: &Path, id: &str) -> Result<GeneratedKeyInfo, RpcError> {
    let lookup = world
        .get_resource::<ContentKeyLookup>()
        .cloned()
        .unwrap_or_default();
    let config_dir = lookup
        .config_dir()
        .map_err(|e| key_err(&ContentKeyError::ConfigDir(e)))?;
    let made = content_key::generate_user_key(&config_dir, root, id).map_err(|e| key_err(&e))?;
    Ok(GeneratedKeyInfo {
        path: made.source.path().map(Path::to_path_buf),
        key_id: made.key.key_id_hex(),
    })
}

fn generate_key(world: &World) -> Result<Value, RpcError> {
    let (root, table) = project(world)?;
    let id = project_id(&table)?;
    let made = generate_project_key(world, &root, &id)?;
    Ok(json!({
        "path": made.path,
        "key_id": made.key_id,
        "note": "Back this file up outside the project: paks sealed with this key open only with it.",
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    root: PathBuf,
    project_id: String,
    manifest_revision: u64,
    config_dir: Option<PathBuf>,
    ignore_env: bool,
    manual_refresh: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusTone {
    Ok,
    Error,
}

/// Cached UI state for Project Settings → Packaging → Content encryption (ADR-14154).
///
/// Key resolution touches the filesystem and canonicalizes parent paths to enforce repository
/// containment, so the UI caches the resolved key status across frames and refreshes only when the
/// project, `[project] id`, manifest revision, lookup settings, or an explicit user action changes.
#[derive(Resource, Debug, Default, Clone)]
pub struct ContentEncryptionUiState {
    cache_key: Option<CacheKey>,
    cached_key: Option<KeyStatusSnapshot>,
    key_refresh_count: u64,
    drawn_profile_rows: usize,
    status_message: Option<(StatusTone, String)>,
    manual_refresh: u64,
    last_action_frame: Option<u64>,
}

impl ContentEncryptionUiState {
    /// How many times key resolution has run from disk/environment for this UI state.
    #[must_use]
    pub fn key_refresh_count(&self) -> u64 {
        self.key_refresh_count
    }

    /// How many profile rows were drawn on the most recent frame (virtualized by the scroll view).
    #[must_use]
    pub fn drawn_profile_rows(&self) -> usize {
        self.drawn_profile_rows
    }

    /// The latest localized UI status message, if any.
    #[must_use]
    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_ref().map(|(_, msg)| msg.as_str())
    }

    /// Marks the cached key status stale so the next frame re-checks environment and key files.
    pub fn request_refresh(&mut self) {
        self.manual_refresh = self.manual_refresh.wrapping_add(1);
    }
}

/// Localized, user-facing sentence for a key lookup failure code (never exposes raw codes or keys).
fn key_error_sentence(code: Option<&str>) -> String {
    match code {
        Some("content_encryption_no_key") => crate::tr!(
            "ed-content-encryption-status-no-key",
            "No content key configured. Generate a per-user key or supply one through the environment."
        ),
        Some("content_encryption_bad_key") => crate::tr!(
            "ed-content-encryption-status-bad-key",
            "The configured content key is invalid. Provide 64 hexadecimal digits."
        ),
        Some("content_encryption_key_in_project") => crate::tr!(
            "ed-content-encryption-status-key-in-project",
            "The content key file must live outside the project and outside any Git repository."
        ),
        Some("content_encryption_key_unreadable") => crate::tr!(
            "ed-content-encryption-status-key-unreadable",
            "The content key file could not be read or written."
        ),
        Some("content_encryption_key_exists") => crate::tr!(
            "ed-content-encryption-status-key-exists",
            "A per-user key file already exists for this project and was left untouched."
        ),
        _ => crate::tr!(
            "ed-content-encryption-status-key-error",
            "The content key could not be loaded."
        ),
    }
}

/// Localized, user-facing sentence for a manifest or profile update error (never exposes raw codes).
fn action_error_sentence(error: &RpcError) -> String {
    let code = error
        .data
        .as_ref()
        .and_then(|d| d.get("code"))
        .and_then(Value::as_str);
    match code {
        Some(
            "content_encryption_no_key"
            | "content_encryption_bad_key"
            | "content_encryption_key_in_project"
            | "content_encryption_key_unreadable"
            | "content_encryption_key_exists",
        ) => key_error_sentence(code),
        Some("content_encryption_unknown_profile") => crate::tr!(
            "ed-content-encryption-error-unknown-profile",
            "That build profile is no longer defined in Regia.toml."
        ),
        Some("content_encryption_bad_manifest") => crate::tr!(
            "ed-content-encryption-error-bad-manifest",
            "Regia.toml could not be validated or saved."
        ),
        _ => crate::tr!(
            "ed-content-encryption-error-generic",
            "Could not update content encryption settings."
        ),
    }
}

/// Draws the Content encryption subsection under Project Settings → Packaging (BLD-06, ADR-14154).
///
/// Toggling a profile writes `Regia.toml` through the shared `editor.content_encryption` path and
/// pushes one entry onto the editor's global undo stack. Generating a key writes only to the
/// per-user key file outside the repository and does not push an undo entry.
#[tracing::instrument(target = "regia_editor", skip_all, name = "content_encryption_section")]
pub fn settings_section(ui: &mut egui::Ui, world: &mut World, state: &mut ProjectSettingsState, root: &Path) {
    let tokens = crate::theme::ui_tokens(ui.ctx());
    if !state.is_loaded()
        && let Err(load_err) = state.load(root)
    {
        ui.separator();
        ui.colored_label(
            tokens.error,
            crate::tr!(
                "ed-content-encryption-load-failed",
                "Could not load Regia.toml: { $error }",
                error = load_err
            ),
        );
        return;
    }

    let heading = crate::tr!("ed-content-encryption-heading", "Content encryption");
    let lookup = world
        .get_resource::<ContentKeyLookup>()
        .cloned()
        .unwrap_or_default();
    let mut ui_state = world
        .remove_resource::<ContentEncryptionUiState>()
        .unwrap_or_default();
    let revision = crate::closure_settings::manifest_revision();
    if !state.is_dirty()
        && ui_state
            .cache_key
            .as_ref()
            .is_some_and(|key| key.manifest_revision != revision)
    {
        let _ = state.load(root);
    }

    let (valid_project_id, profiles) = match state.manifest() {
        Some(table) => (project_id(table).ok(), profile_list(table)),
        None => (None, Vec::new()),
    };
    let key_snapshot = if let Some(id) = valid_project_id.as_deref() {
        let desired = CacheKey {
            root: root.to_path_buf(),
            project_id: id.to_owned(),
            manifest_revision: revision,
            config_dir: lookup.config_dir.clone(),
            ignore_env: lookup.ignore_env,
            manual_refresh: ui_state.manual_refresh,
        };
        if ui_state.cache_key.as_ref() != Some(&desired) {
            let resolved = KeyStatusSnapshot::resolve(&lookup, root, id);
            ui_state.key_refresh_count = ui_state.key_refresh_count.saturating_add(1);
            ui_state.cache_key = Some(desired);
            ui_state.cached_key = Some(resolved);
        }
        ui_state.cached_key.clone()
    } else {
        ui_state.cache_key = None;
        ui_state.cached_key = None;
        None
    };

    let any_client_encrypted = profiles.iter().any(|row| !row.server && row.encrypt_content);
    let key_found = key_snapshot.as_ref().is_some_and(|s| s.found);
    let user_file_exists = key_snapshot.as_ref().is_some_and(|s| s.user_file_exists);

    let mut generate_clicked = false;
    let mut refresh_clicked = false;
    let mut pending_toggle: Option<(String, bool)> = None;
    let mut drawn_rows = 0usize;

    ui.separator();
    ui.scope(|ui| {
        crate::a11y_bridge::region(ui, egui::accesskit::Role::Region, &heading);
        ui.strong(&heading);

        // Plain explanation of the embedded-key security boundary (ADR-12694 (3), ADR-14154).
        egui::Frame::new()
            .fill(tokens.well)
            .stroke(egui::Stroke::new(1.0, tokens.line))
            .corner_radius(egui::CornerRadius::same(crate::theme::CONTROL_RADIUS))
            .inner_margin(ui.spacing().item_spacing)
            .show(ui, |ui| {
                ui.label(crate::tr!(
                    "ed-content-encryption-limit-note",
                    "A key built into a game deters casual extraction of its paks; it is not copy protection or DRM. Keep the key outside the repository."
                ));
            });

        // Key status summary (source, path, and key id only; never key bytes).
        match (&valid_project_id, &key_snapshot) {
            (None, _) => {
                ui.colored_label(
                    tokens.warn,
                    crate::tr!(
                        "ed-content-encryption-missing-project-id",
                        "Set a non-empty [project] id in Regia.toml before configuring content encryption."
                    ),
                );
            }
            (Some(_), Some(snapshot)) if snapshot.found => {
                let source = snapshot
                    .source
                    .map(KeySourceKind::display_label)
                    .unwrap_or_default();
                let key_id = snapshot.key_id.as_deref().unwrap_or("");
                ui.colored_label(
                    tokens.accents.ok,
                    crate::tr!(
                        "ed-content-encryption-key-ready",
                        "Key ready — { $source } (id: { $key_id })",
                        source = source,
                        key_id = key_id
                    ),
                );
                if let Some(path) = &snapshot.path {
                    ui.weak(crate::tr!(
                        "ed-content-encryption-key-path",
                        "Key file: { $path }",
                        path = path.display().to_string()
                    ));
                }
            }
            (Some(_), Some(snapshot)) => {
                let is_missing_only = snapshot.error_code == Some("content_encryption_no_key");
                let color = if any_client_encrypted || !is_missing_only {
                    tokens.error
                } else {
                    tokens.warn
                };
                ui.colored_label(color, key_error_sentence(snapshot.error_code));
                if let Some(user_file) = &snapshot.user_file {
                    ui.weak(crate::tr!(
                        "ed-content-encryption-user-key-path",
                        "Per-user key path: { $path }",
                        path = user_file.display().to_string()
                    ));
                }
            }
            (Some(_), None) => {}
        }

        // Key actions: Generate per-user key outside repo, and Refresh cached key status.
        ui.horizontal_wrapped(|ui| {
            let can_generate = valid_project_id.is_some() && !user_file_exists;
            let generate_label = crate::tr!("ed-content-encryption-generate-key", "Generate key");
            let generate_response = ui.add_enabled(can_generate, egui::Button::new(generate_label));
            let disabled_reason = if valid_project_id.is_none() {
                crate::tr!(
                    "ed-content-encryption-generate-needs-id",
                    "Set a non-empty [project] id in Regia.toml first."
                )
            } else {
                crate::tr!(
                    "ed-content-encryption-generate-key-exists",
                    "A per-user key file already exists for this project. Existing keys are never overwritten."
                )
            };
            let generate_response = generate_response
                .on_hover_text(crate::tr!(
                    "ed-content-encryption-generate-key-hint",
                    "Create a new random key file outside the repository. Existing keys are never replaced."
                ))
                .on_disabled_hover_text(disabled_reason);
            if generate_response.clicked() {
                generate_clicked = true;
            }

            let refresh_label = crate::tr!("ed-content-encryption-refresh-key", "Refresh key status");
            if ui
                .button(refresh_label)
                .on_hover_text(crate::tr!(
                    "ed-content-encryption-refresh-key-hint",
                    "Re-check environment variables and the per-user key file."
                ))
                .clicked()
            {
                refresh_clicked = true;
            }
        });

        ui.label(crate::tr!(
            "ed-content-encryption-profiles-heading",
            "Build profiles"
        ));
        if profiles.is_empty() {
            ui.weak(crate::tr!(
                "ed-content-encryption-no-profiles",
                "No named build profiles in Regia.toml. Add a [profiles.<name>] table to opt in per profile."
            ));
        } else {
            let row_height = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
            let max_height = (row_height * 8.0).max(row_height);
            egui::ScrollArea::vertical()
                .id_salt("content_encryption_profiles")
                .max_height(max_height)
                .show_rows(ui, row_height, profiles.len(), |ui, range| {
                    for row in &profiles[range] {
                        drawn_rows += 1;
                        ui.horizontal(|ui| {
                            let mut on = row.encrypt_content;
                            let checkbox_enabled = valid_project_id.is_some() && (!row.server || row.encrypt_content);
                            let checkbox_label = crate::tr!(
                                "ed-content-encryption-profile-checkbox",
                                "Encrypt paks for profile { $profile }",
                                profile = row.name.as_str()
                            );
                            let disabled_tip = if row.server {
                                crate::tr!(
                                    "ed-content-encryption-server-note",
                                    "Server profiles ship plaintext paks and ignore content encryption."
                                )
                            } else {
                                crate::tr!(
                                    "ed-content-encryption-missing-project-id",
                                    "Set a non-empty [project] id in Regia.toml before configuring content encryption."
                                )
                            };
                            let response = ui
                                .add_enabled_ui(checkbox_enabled, |ui| ui.checkbox(&mut on, checkbox_label))
                                .inner
                                .on_disabled_hover_text(disabled_tip);
                            if response.changed() {
                                pending_toggle = Some((row.name.clone(), on));
                            }
                            if row.server {
                                if row.encrypt_content {
                                    ui.colored_label(
                                        tokens.warn,
                                        crate::tr!(
                                            "ed-content-encryption-server-ignored-warn",
                                            "Server profile ignores this flag and ships plaintext paks."
                                        ),
                                    );
                                } else {
                                    ui.weak(crate::tr!(
                                        "ed-content-encryption-server-badge",
                                        "Server profile (plain)"
                                    ));
                                }
                            } else if row.encrypt_content && !key_found {
                                ui.colored_label(
                                    tokens.warn,
                                    crate::tr!(
                                        "ed-content-encryption-profile-needs-key",
                                        "Key required before packaging"
                                    ),
                                );
                            }
                        });
                    }
                });
        }

        if let Some((tone, message)) = &ui_state.status_message {
            let color = match tone {
                StatusTone::Ok => tokens.accents.ok,
                StatusTone::Error => tokens.error,
            };
            ui.colored_label(color, message);
        }
    });

    ui_state.drawn_profile_rows = drawn_rows;

    // egui can rerun a frame after request_discard; execute at most one UI action per frame.
    let frame = ui.ctx().cumulative_frame_nr();
    let any_action = refresh_clicked || generate_clicked || pending_toggle.is_some();
    if any_action && ui_state.last_action_frame != Some(frame) {
        ui_state.last_action_frame = Some(frame);
        if refresh_clicked {
            ui_state.request_refresh();
            ui_state.status_message = Some((
                StatusTone::Ok,
                crate::tr!("ed-content-encryption-refreshed-toast", "Key status refreshed."),
            ));
        }

        if generate_clicked && let Some(id) = valid_project_id.as_deref() {
            match generate_project_key(world, root, id) {
                Ok(made) => {
                    ui_state.request_refresh();
                    ui_state.status_message = Some((
                        StatusTone::Ok,
                        crate::tr!(
                            "ed-content-encryption-generated-toast",
                            "Generated per-user key (id: { $key_id }). Back it up outside the project.",
                            key_id = made.key_id
                        ),
                    ));
                }
                Err(error) => {
                    ui_state.request_refresh();
                    ui_state.status_message = Some((StatusTone::Error, action_error_sentence(&error)));
                }
            }
        }

        if let Some((profile, on)) = pending_toggle
            && let Some(id) = valid_project_id.as_deref()
        {
            match apply_profile_encrypt(world, root, id, &profile, on, Some(state)) {
                Ok(_) => {
                    let message = if on {
                        crate::tr!(
                            "ed-content-encryption-enabled-toast",
                            "Content encryption enabled for profile { $profile }.",
                            profile = profile.as_str()
                        )
                    } else {
                        crate::tr!(
                            "ed-content-encryption-disabled-toast",
                            "Content encryption disabled for profile { $profile }.",
                            profile = profile.as_str()
                        )
                    };
                    ui_state.status_message = Some((StatusTone::Ok, message));
                }
                Err(error) => {
                    ui_state.status_message = Some((StatusTone::Error, action_error_sentence(&error)));
                }
            }
        }
    }

    world.insert_resource(ui_state);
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
            description: "Build-profile pak encryption (ADR-13430). status (default) lists [profiles.<name>] with encrypt_content and whether the project content key is found (source env, env_file or user_file, and its key_id; never the key). set { profile, on } turns encrypt_content on or off in Regia.toml as one undo entry. generate_key writes a new random key to the per-user key file outside the project (never replaced). A key built into a game deters casual extraction; it is not copy protection. Errors: content_encryption_no_project, content_encryption_bad_manifest, content_encryption_bad_params, content_encryption_unknown_profile, content_encryption_no_key, content_encryption_bad_key, content_encryption_key_in_project, content_encryption_key_unreadable, content_encryption_key_exists, config_dir_unresolved, config_dir_remote.",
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
