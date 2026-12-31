// SPDX-License-Identifier: MPL-2.0
//! Named presets of extension settings, per user or per project (ADR-13147).
//!
//! A preset is the values of one extension's settings of one scope ([`SettingScope`]) under a
//! name: a viewport tool's brush size, falloff and mode saved as `Fine detail` and recalled with
//! one click. A **user** preset holds the extension's user settings and is offered in every
//! project; a **project** preset holds its project settings and is offered only in the project it
//! was saved in. Applying a preset sets each value through [`super::settings::set`], so a value the
//! setting no longer accepts (the extension changed its type or range) or a setting the extension
//! no longer declares is skipped and reported, not forced.
//!
//! Storage needs no new file format: every preset value is a key of `editor_prefs.ron` outside the
//! registry, which the file already keeps (as user settings are kept):
//! `extension_preset.user.<ext>.<preset>.<setting>` and
//! `extension_preset.project.<hash>.<ext>.<preset>.<setting>`, where `<hash>` is 16 hex digits of
//! the FNV-1a hash of the project's canonical path. Presets are settings, not document edits, so
//! saving, applying and deleting one is not undoable (each setting keeps its Reset).
//!
//! The agent surface is `editor.extension_presets` (`book/agents/editor-extensions.md`).

use std::collections::BTreeMap;
use std::path::Path;

use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::settings::{self, SettingDesc, SettingScope};
use crate::editor_prefs::{EditorPreferences, PrefValue};

/// The first segment of every preset key in the preferences file.
const PREFIX: &str = "extension_preset";

/// The most characters in a preset name.
pub const NAME_MAX: usize = 40;

/// A saved preset.
#[derive(Debug, Clone, PartialEq)]
pub struct Preset {
    /// The extension id.
    pub extension: String,
    /// User or project.
    pub scope: SettingScope,
    /// The name.
    pub name: String,
    /// Setting name (the part of the key after `<ext>.`) → value.
    pub values: BTreeMap<String, PrefValue>,
}

/// What applying a preset did.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Applied {
    /// The setting keys set.
    pub applied: Vec<String>,
    /// The setting keys left as they were, each with the reason.
    pub skipped: Vec<(String, String)>,
}

/// Why a preset operation did nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetError {
    /// The name is empty, too long or has a character outside letters, digits, space, `_`, `-`.
    BadName(String),
    /// No preset of that name (extension, scope, name).
    NotFound(String),
    /// The extension declares no live setting of the scope (extension, scope).
    NoSettings(String),
    /// A project preset with no project open.
    NoProject,
}

impl PresetError {
    /// The lowercase protocol code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadName(_) => "extension_preset_bad_name",
            Self::NotFound(_) => "extension_preset_not_found",
            Self::NoSettings(_) => "extension_preset_no_settings",
            Self::NoProject => "no_project",
        }
    }

    /// The message.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::BadName(name) => {
                format!("`{name}`: a preset name is 1 to {NAME_MAX} letters, digits, spaces, `_` and `-`")
            }
            Self::NotFound(what) => format!("no preset {what}"),
            Self::NoSettings(what) => format!("{what} has no settings to keep in a preset"),
            Self::NoProject => "no project is open in the editor".to_owned(),
        }
    }
}

/// `name` trimmed when it is a valid preset name.
///
/// # Errors
///
/// [`PresetError::BadName`].
pub fn check_name(name: &str) -> Result<String, PresetError> {
    let trimmed = name.trim();
    let ok = !trimmed.is_empty()
        && trimmed.chars().count() <= NAME_MAX
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_' | '-'));
    if ok {
        Ok(trimmed.to_owned())
    } else {
        Err(PresetError::BadName(name.to_owned()))
    }
}

/// 64-bit FNV-1a.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The key segment naming `root`: the hash of its canonical path (the path as given when it
/// cannot be resolved), so a project is the same wherever its path is spelled from.
fn project_segment(root: &Path) -> String {
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let text = canonical.to_string_lossy().replace('\\', "/");
    format!("{:016x}", fnv1a(text.as_bytes()))
}

/// The key prefix of the presets of `scope` (ending in `.`); `None` for project scope with no
/// project open.
fn scope_prefix(world: &World, scope: SettingScope) -> Option<String> {
    match scope {
        SettingScope::User => Some(format!("{PREFIX}.user.")),
        SettingScope::Project => world
            .get_resource::<crate::agent_ext::EditorProject>()
            .and_then(|project| project.root.as_deref())
            .map(|root| format!("{PREFIX}.project.{}.", project_segment(root))),
    }
}

/// The live settings of `extension` in `scope`.
fn extension_settings(world: &World, extension: &str, scope: SettingScope) -> Vec<SettingDesc> {
    settings::settings(world)
        .into_iter()
        .map(|(_, desc)| desc)
        .filter(|desc| desc.scope == scope && desc.extension() == extension)
        .collect()
}

/// Every saved preset of `scope` (of `extension` only, when given), by extension and name.
/// Project presets are those of the open project (none with no project open).
#[must_use]
pub fn presets(world: &World, scope: SettingScope, extension: Option<&str>) -> Vec<Preset> {
    let (Some(prefix), Some(prefs)) = (
        scope_prefix(world, scope),
        world.get_resource::<EditorPreferences>(),
    ) else {
        return Vec::new();
    };
    let mut found: BTreeMap<(String, String), BTreeMap<String, PrefValue>> = BTreeMap::new();
    for key in prefs.unknown_keys() {
        let Some(rest) = key.strip_prefix(prefix.as_str()) else {
            continue;
        };
        let mut parts = rest.splitn(3, '.');
        let (Some(ext), Some(name), Some(setting)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if extension.is_some_and(|wanted| wanted != ext) {
            continue;
        }
        if let Some(value) = prefs.extra(key) {
            found
                .entry((ext.to_owned(), name.to_owned()))
                .or_default()
                .insert(setting.to_owned(), value.clone());
        }
    }
    found
        .into_iter()
        .map(|((extension, name), values)| Preset {
            extension,
            scope,
            name,
            values,
        })
        .collect()
}

fn describe(extension: &str, scope: SettingScope, name: &str) -> String {
    format!("`{name}` ({} preset of {extension})", scope.name())
}

/// Removes every stored value of one preset; whether there was one.
fn remove(world: &mut World, prefix: &str, extension: &str, name: &str) -> bool {
    let start = format!("{prefix}{extension}.{name}.");
    let Some(mut prefs) = world.get_resource_mut::<EditorPreferences>() else {
        return false;
    };
    let keys: Vec<String> = prefs
        .unknown_keys()
        .into_iter()
        .filter(|key| key.starts_with(start.as_str()))
        .map(str::to_owned)
        .collect();
    for key in &keys {
        prefs.set_extra(key, None);
    }
    !keys.is_empty()
}

/// Saves the current values of `extension`'s settings of `scope` as the preset `name`, replacing a
/// preset of that name. Returns the preset.
///
/// # Errors
///
/// [`PresetError::BadName`], [`PresetError::NoSettings`], [`PresetError::NoProject`].
pub fn save(
    world: &mut World,
    extension: &str,
    scope: SettingScope,
    name: &str,
) -> Result<Preset, PresetError> {
    let name = check_name(name)?;
    let prefix = scope_prefix(world, scope).ok_or(PresetError::NoProject)?;
    let descs = extension_settings(world, extension, scope);
    if descs.is_empty() {
        return Err(PresetError::NoSettings(format!(
            "{extension} ({} scope)",
            scope.name()
        )));
    }
    let values: BTreeMap<String, PrefValue> = descs
        .iter()
        .filter_map(|desc| settings::get(world, &desc.key).map(|value| (desc.name().to_owned(), value)))
        .collect();
    remove(world, &prefix, extension, &name);
    let mut prefs = world.get_resource_or_insert_with(EditorPreferences::default);
    for (setting, value) in &values {
        prefs.set_extra(
            &format!("{prefix}{extension}.{name}.{setting}"),
            Some(value.clone()),
        );
    }
    Ok(Preset {
        extension: extension.to_owned(),
        scope,
        name,
        values,
    })
}

/// Sets `extension`'s settings to the preset `name`'s values.
///
/// # Errors
///
/// [`PresetError::NotFound`], [`PresetError::NoProject`].
pub fn apply(
    world: &mut World,
    extension: &str,
    scope: SettingScope,
    name: &str,
) -> Result<Applied, PresetError> {
    if scope_prefix(world, scope).is_none() {
        return Err(PresetError::NoProject);
    }
    let name = name.trim();
    let preset = presets(world, scope, Some(extension))
        .into_iter()
        .find(|preset| preset.name == name)
        .ok_or_else(|| PresetError::NotFound(describe(extension, scope, name)))?;
    let live = extension_settings(world, extension, scope);
    let mut applied = Applied::default();
    for (setting, value) in &preset.values {
        let key = format!("{extension}.{setting}");
        if !live.iter().any(|desc| desc.key == key) {
            applied
                .skipped
                .push((key, "the extension no longer declares it".to_owned()));
            continue;
        }
        match settings::set(world, &key, value) {
            Ok(_) => applied.applied.push(key),
            Err(error) => applied.skipped.push((key, error.message())),
        }
    }
    Ok(applied)
}

/// Deletes the preset `name`.
///
/// # Errors
///
/// [`PresetError::NotFound`], [`PresetError::NoProject`].
pub fn delete(
    world: &mut World,
    extension: &str,
    scope: SettingScope,
    name: &str,
) -> Result<(), PresetError> {
    let prefix = scope_prefix(world, scope).ok_or(PresetError::NoProject)?;
    let name = name.trim();
    if remove(world, &prefix, extension, name) {
        Ok(())
    } else {
        Err(PresetError::NotFound(describe(extension, scope, name)))
    }
}

// ---------------------------------------------------------------------------------------------
// UI

/// The preset row's typed name and chosen preset, per extension and scope.
#[derive(Resource, Debug, Clone, Default)]
pub struct PresetRows {
    /// `(scope, extension)` → (the name typed for Save, the preset chosen for Apply and Delete).
    rows: BTreeMap<(SettingScope, String), (String, String)>,
    /// The frame whose click was already applied.
    frame: u64,
    /// The last outcome, shown under the row (scope, extension, text).
    message: Option<(SettingScope, String, String)>,
}

enum RowAction {
    Save(String),
    Apply(String),
    Delete(String),
}

/// The preset row of one extension group in Preferences or Project Settings: a list of the saved
/// presets with Apply and Delete, and a name field with Save. Every control is a focusable widget
/// with an accessible name.
pub fn preset_row(ui: &mut egui::Ui, world: &mut World, scope: SettingScope, extension: &str) {
    let saved = presets(world, scope, Some(extension));
    let key = (scope, extension.to_owned());
    let (mut typed, mut chosen) = world
        .get_resource_or_insert_with(PresetRows::default)
        .rows
        .get(&key)
        .cloned()
        .unwrap_or_default();
    if !saved.iter().any(|preset| preset.name == chosen) {
        chosen = saved
            .first()
            .map(|preset| preset.name.clone())
            .unwrap_or_default();
    }
    let mut action = None;
    ui.horizontal(|ui| {
        let label = ui.label(tr!("ed-extension-presets", "Presets"));
        if saved.is_empty() {
            ui.weak(tr!("ed-extension-presets-none", "(none saved)"));
        } else {
            let combo = egui::ComboBox::from_id_salt(("extension_presets", scope.name(), extension))
                .selected_text(chosen.as_str())
                .show_ui(ui, |ui| {
                    for preset in &saved {
                        ui.selectable_value(&mut chosen, preset.name.clone(), preset.name.as_str());
                    }
                })
                .response;
            let _ = combo.labelled_by(label.id);
            if ui
                .button(tr!("ed-extension-presets-apply", "Apply"))
                .on_hover_text(tr!(
                    "ed-extension-presets-apply-tip",
                    "Set these settings to the preset { $name }",
                    name = chosen.as_str()
                ))
                .clicked()
            {
                action = Some(RowAction::Apply(chosen.clone()));
            }
            if ui
                .button(tr!("ed-extension-presets-delete", "Delete"))
                .on_hover_text(tr!(
                    "ed-extension-presets-delete-tip",
                    "Delete the preset { $name }",
                    name = chosen.as_str()
                ))
                .clicked()
            {
                action = Some(RowAction::Delete(chosen.clone()));
            }
        }
        let name_label = ui.label(tr!("ed-extension-presets-name", "Name"));
        ui.add(
            crate::controls::floor_singleline(ui, &mut typed)
                .hint_text(tr!("ed-extension-presets-name-hint", "preset name"))
                .desired_width(ui.spacing().text_edit_width * 0.6),
        )
        .labelled_by(name_label.id);
        let valid = check_name(&typed).is_ok();
        if ui
            .add_enabled(valid, egui::Button::new(tr!("ed-extension-presets-save", "Save")))
            .on_hover_text(tr!(
                "ed-extension-presets-save-tip",
                "Save the current values as a preset (a preset of the same name is replaced)"
            ))
            .on_disabled_hover_text(tr!(
                "ed-extension-presets-name-rule",
                "A name is 1 to { $max } letters, digits, spaces, _ and -",
                max = NAME_MAX
            ))
            .clicked()
        {
            action = Some(RowAction::Save(typed.clone()));
        }
    });
    let frame = ui.ctx().cumulative_frame_nr();
    let mut rows = world.resource_mut::<PresetRows>();
    rows.rows.insert(key, (typed, chosen));
    let message = rows
        .message
        .as_ref()
        .filter(|(s, e, _)| *s == scope && e == extension)
        .map(|(_, _, text)| text.clone());
    // egui can run a panel's UI twice in one frame: a click is applied once per frame.
    let fresh = rows.frame != frame;
    if action.is_some() && fresh {
        rows.frame = frame;
    }
    if let Some(text) = message {
        ui.weak(text);
    }
    let Some(action) = action.filter(|_| fresh) else {
        return;
    };
    let text = match action {
        RowAction::Save(name) => match save(world, extension, scope, &name) {
            Ok(preset) => tr!(
                "ed-extension-presets-saved",
                "Saved { $name }",
                name = preset.name
            ),
            Err(error) => error.message(),
        },
        RowAction::Apply(name) => match apply(world, extension, scope, &name) {
            Ok(done) if done.skipped.is_empty() => {
                tr!("ed-extension-presets-applied", "Applied { $name }", name = name)
            }
            Ok(done) => tr!(
                "ed-extension-presets-applied-skipped",
                "Applied { $name }; skipped { $skipped }",
                name = name,
                skipped = done
                    .skipped
                    .iter()
                    .map(|(key, why)| format!("{key} ({why})"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Err(error) => error.message(),
        },
        RowAction::Delete(name) => match delete(world, extension, scope, &name) {
            Ok(()) => tr!("ed-extension-presets-deleted", "Deleted { $name }", name = name),
            Err(error) => error.message(),
        },
    };
    world.resource_mut::<PresetRows>().message = Some((scope, extension.to_owned(), text));
}

// ---------------------------------------------------------------------------------------------
// Agent protocol

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn rpc(error: &PresetError) -> RpcError {
    let code = match error {
        PresetError::NotFound(_) | PresetError::NoProject => protocol::NOT_FOUND,
        PresetError::BadName(_) | PresetError::NoSettings(_) => protocol::INVALID_PARAMS,
    };
    RpcError::new(
        code,
        error.code(),
        error.message(),
        "editor.extension_presets with no save, apply or delete lists the presets; editor.extension_settings lists the settings",
    )
}

fn preset_json(preset: &Preset) -> Value {
    let values: serde_json::Map<String, Value> = preset
        .values
        .iter()
        .map(|(setting, value)| (setting.clone(), value.to_json()))
        .collect();
    json!({
        "extension": preset.extension,
        "scope": preset.scope.name(),
        "name": preset.name,
        "values": values,
    })
}

fn extension_presets(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let text = |name: &str| -> Result<Option<String>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(RpcError::invalid_params(format!(
                "editor.extension_presets: `{name}` is a string"
            ))),
        }
    };
    let scope = match text("scope")?.as_deref() {
        None | Some("user") => SettingScope::User,
        Some("project") => SettingScope::Project,
        Some(other) => {
            return Err(RpcError::invalid_params(format!(
                "editor.extension_presets: `scope` is `user` or `project`, not `{other}`"
            )));
        }
    };
    let extension = text("extension")?;
    let (save_name, apply_name, delete_name) = (text("save")?, text("apply")?, text("delete")?);
    let asked = [&save_name, &apply_name, &delete_name]
        .iter()
        .filter(|name| name.is_some())
        .count();
    if asked > 1 {
        return Err(RpcError::invalid_params(
            "editor.extension_presets: pass one of `save`, `apply` and `delete`".to_owned(),
        ));
    }
    let mut result = serde_json::Map::new();
    if asked == 1 {
        let ext = extension.as_deref().ok_or_else(|| {
            RpcError::invalid_params(
                "editor.extension_presets: `extension` is required with `save`, `apply` or `delete`"
                    .to_owned(),
            )
        })?;
        if let Some(name) = &save_name {
            let preset = save(world, ext, scope, name).map_err(|e| rpc(&e))?;
            result.insert("saved".to_owned(), preset_json(&preset));
        } else if let Some(name) = &apply_name {
            let done = apply(world, ext, scope, name).map_err(|e| rpc(&e))?;
            result.insert("applied".to_owned(), json!(done.applied));
            result.insert(
                "skipped".to_owned(),
                Value::Array(
                    done.skipped
                        .iter()
                        .map(|(key, reason)| json!({ "key": key, "reason": reason }))
                        .collect(),
                ),
            );
        } else if let Some(name) = &delete_name {
            delete(world, ext, scope, name).map_err(|e| rpc(&e))?;
            result.insert("deleted".to_owned(), json!(name.trim()));
        }
    } else if scope == SettingScope::Project && scope_prefix(world, scope).is_none() {
        return Err(rpc(&PresetError::NoProject));
    }
    let rows: Vec<Value> = presets(world, scope, extension.as_deref())
        .iter()
        .map(preset_json)
        .collect();
    result.insert("presets".to_owned(), Value::Array(rows));
    Ok(Value::Object(result))
}

/// The agent method of extension setting presets, installed with the other extension methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.extension_presets",
            tool: "editor_extension_presets",
            description: "Lists, saves, applies or deletes named presets of an extension's settings, as the Presets row under each extension in Preferences (user scope) and Project Settings (project scope) does. A preset keeps the values of the extension's settings of its scope; user presets are offered in every project, project presets only in the project they were saved in. Both are kept with the editor preferences, so they survive a restart. Applying sets each value as editor.extension_settings does and reports the settings it skipped. Not undoable (settings are not document edits). Errors: extension_preset_bad_name, extension_preset_not_found, extension_preset_no_settings, no_project.",
            params: &[
                ParamSchema {
                    name: "extension",
                    kind: "string",
                    required: false,
                    description: "The extension id; required with save, apply and delete. Without it, every extension's presets are listed.",
                },
                ParamSchema {
                    name: "scope",
                    kind: "string",
                    required: false,
                    description: "user (default) or project.",
                },
                ParamSchema {
                    name: "save",
                    kind: "string",
                    required: false,
                    description: "Save the current values under this name (1 to 40 letters, digits, spaces, _ and -), replacing a preset of the same name.",
                },
                ParamSchema {
                    name: "apply",
                    kind: "string",
                    required: false,
                    description: "Set the settings to this preset's values.",
                },
                ParamSchema {
                    name: "delete",
                    kind: "string",
                    required: false,
                    description: "Delete this preset.",
                },
            ],
            result: "{ presets: [{ extension, scope, name, values }], saved?, applied?: [key], skipped?: [{ key, reason }], deleted? }",
            mutating: true,
            permission: Permission::EditScene,
        },
        extension_presets as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_names_are_checked_and_trimmed() {
        assert_eq!(check_name("  Fine detail ").as_deref(), Ok("Fine detail"));
        assert_eq!(check_name("wide-2_b").as_deref(), Ok("wide-2_b"));
        for bad in ["", "   ", "a.b", "x/y", &"n".repeat(NAME_MAX + 1)] {
            assert!(check_name(bad).is_err(), "{bad:?} should be refused");
        }
    }

    #[test]
    fn the_project_segment_is_sixteen_hex_digits() {
        let segment = project_segment(Path::new("/no/such/project"));
        assert_eq!(segment.len(), 16);
        assert!(segment.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(segment, project_segment(Path::new("/no/such/project")));
        assert_ne!(segment, project_segment(Path::new("/no/such/other")));
    }
}
