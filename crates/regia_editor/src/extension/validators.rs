// SPDX-License-Identifier: MPL-2.0
//! Asset validators extensions register (ADR-13370).
//!
//! An editor-audience extension registers a [`Validator`] through
//! [`ToolExtensionContext::register_asset_validator`](super::ToolExtensionContext::register_asset_validator).
//! Its name is `<extension id>.<name>`. The editor runs it with the built-in validators on every
//! validation run: after a save, on demand (the Content Browser's Validate, Problems' Re-run,
//! `editor.asset_validate`, `asset.validate`) and before a commit. Its findings fill the Problems
//! panel as the built-ins' do.
//!
//! Each validator also gets a project-scope switch, the setting `<extension id>.validate_<name>`
//! (on by default). It shows in Project Settings under the extension's name and is stored in
//! `Regia.toml`'s `[extensions.settings.<extension id>]`, so no new file format is needed. A
//! validator that is switched off is left out of every run.
//!
//! The agent surface is `editor.extension_validators` (`book/agents/editor-extensions.md`).

use std::sync::Arc;

use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_asset_pipeline::validators::ValidatorRegistry;
use regia_ecs::prelude::*;
use regia_framework::extension::ExtensionRegistry;
use regia_framework::extension::registry::RegistrationKind;
use serde_json::{Value, json};

pub use regia_asset_pipeline::asset_graph::{AssetEntry, AssetKind};
pub use regia_asset_pipeline::validators::{Finding, Severity, ValidationContext, Validator, Verdict};

use super::context::EditorExtensions;
use super::settings::{self, SettingDesc, SettingScope};
use crate::editor_prefs::PrefValue;

/// The prefix of a validator's switch name: `<ext>.<name>` is switched by `<ext>.validate_<name>`.
pub const SWITCH_PREFIX: &str = "validate_";

/// The key of the project setting that switches the validator `id` (`<ext>.<name>`) on or off.
/// `None` when `id` is not `<ext>.<name>`.
#[must_use]
pub fn switch_key(id: &str) -> Option<String> {
    let (extension, name) = id.split_once('.')?;
    (!extension.is_empty() && !name.is_empty()).then(|| format!("{extension}.{SWITCH_PREFIX}{name}"))
}

/// The switch setting [`ToolExtensionContext::register_asset_validator`] adds for a validator.
///
/// [`ToolExtensionContext::register_asset_validator`]: super::ToolExtensionContext::register_asset_validator
pub(crate) fn switch_setting(id: &str, description: &str) -> Option<SettingDesc> {
    let key = switch_key(id)?;
    let name = id.split_once('.').map_or(id, |(_, name)| name);
    Some(SettingDesc {
        key,
        title: tr!(
            "ed-extension-validator-switch-title",
            "Validator: { $name }",
            name = name
        ),
        description: if description.trim().is_empty() {
            tr!(
                "ed-extension-validator-switch-runs",
                "Runs the asset validator { $id } with the built-in validators.",
                id = id
            )
        } else {
            tr!(
                "ed-extension-validator-switch-runs-described",
                "Runs the asset validator { $id }: { $description }",
                id = id,
                description = description
            )
        },
        scope: SettingScope::Project,
        default: PrefValue::Bool(true),
        min: None,
        max: None,
        choices: Vec::new(),
    })
}

/// One live extension validator.
#[derive(Clone)]
pub struct LiveValidator {
    /// `<ext>.<name>`.
    pub id: String,
    /// The extension that registered it.
    pub owner: String,
    /// Its project switch (`<ext>.validate_<name>`).
    pub switch: String,
    /// The validator.
    pub validator: Arc<dyn Validator>,
}

/// Every live extension validator by id. An entry counts only while the extension registry still
/// records its owner's registration, so a disabled or reloading extension's validator is out.
#[must_use]
pub fn live(world: &World) -> Vec<LiveValidator> {
    let (Some(editor), Some(registry)) = (
        world.get_resource::<EditorExtensions>(),
        world.get_resource::<ExtensionRegistry>(),
    ) else {
        return Vec::new();
    };
    editor
        .validators
        .iter()
        .filter(|(id, (owner, _))| {
            registry.owner_of(RegistrationKind::AssetValidator, id) == Some(owner.as_str())
        })
        .map(|(id, (owner, validator))| LiveValidator {
            id: id.clone(),
            owner: owner.clone(),
            switch: switch_key(id).unwrap_or_default(),
            validator: Arc::clone(validator),
        })
        .collect()
}

/// Whether the live validator's switch is on. A switch that is not live (the extension did not
/// get the setting) reads as on.
fn switched_on(world: &World, validator: &LiveValidator) -> bool {
    settings::get(world, &validator.switch) != Some(PrefValue::Bool(false))
}

/// The live extension validators whose project switch is on, for a validation run.
#[must_use]
pub fn enabled(world: &World) -> Vec<Arc<dyn Validator>> {
    live(world)
        .into_iter()
        .filter(|validator| switched_on(world, validator))
        .map(|validator| validator.validator)
        .collect()
}

/// The extension validators a run takes along, gathered on the editor thread
/// ([`enabled`]) for a worker to own.
#[derive(Clone, Default)]
pub struct RunValidators(pub Vec<Arc<dyn Validator>>);

impl RunValidators {
    /// The switched-on extension validators of `world`.
    #[must_use]
    pub fn enabled(world: &World) -> Self {
        Self(enabled(world))
    }
}

impl std::fmt::Debug for RunValidators {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.0.iter().map(|v| v.name())).finish()
    }
}

/// A shared validator registered into a run's [`ValidatorRegistry`].
struct Shared(Arc<dyn Validator>);

impl Validator for Shared {
    fn name(&self) -> &str {
        self.0.name()
    }

    fn description(&self) -> &str {
        self.0.description()
    }

    fn validate(&self, ctx: &ValidationContext<'_>, asset: &AssetEntry) -> Verdict {
        self.0.validate(ctx, asset)
    }
}

/// Adds `validators` to `registry` after its built-ins. A name the registry already holds is
/// skipped with a warning (an extension id cannot shadow a built-in, which has no `.`).
pub fn add_to(registry: &mut ValidatorRegistry, validators: &[Arc<dyn Validator>]) {
    for validator in validators {
        if let Err(error) = registry.register(Box::new(Shared(Arc::clone(validator)))) {
            tracing::warn!(%error, "extension validator not added to the run");
        }
    }
}

/// [`add_to`] with the switched-on validators of `world`.
pub fn add_enabled(world: &World, registry: &mut ValidatorRegistry) {
    add_to(registry, &enabled(world));
}

// ---------------------------------------------------------------------------------------------
// Agent protocol

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

fn row_json(world: &World, validator: &LiveValidator) -> Value {
    json!({
        "id": validator.id,
        "description": validator.validator.description(),
        "owner": validator.owner,
        "extension": super::actions::display_name(world, &validator.owner),
        "switch": validator.switch,
        "enabled": switched_on(world, validator),
    })
}

fn not_found(id: &str) -> RpcError {
    RpcError::new(
        protocol::NOT_FOUND,
        "extension_validator_not_found",
        format!("no live extension validator `{id}`"),
        "editor.extension_validators with no id lists them",
    )
}

/// `editor.extension_validators { id?, enabled? }`.
fn extension_validators(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!("extension_validators").entered();
    let id = match params.get("id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) => Some(id.clone()),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`id` is a validator id (<extension>.<name>)",
            ));
        }
    };
    let enabled = match params.get("enabled") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(on)) => Some(*on),
        Some(_) => return Err(RpcError::invalid_params("`enabled` is true or false")),
    };
    let Some(id) = id else {
        if enabled.is_some() {
            return Err(RpcError::invalid_params("`enabled` needs the validator's `id`"));
        }
        let rows: Vec<Value> = live(world).iter().map(|v| row_json(world, v)).collect();
        return Ok(json!({ "validators": rows }));
    };
    let validator = live(world)
        .into_iter()
        .find(|v| v.id == id)
        .ok_or_else(|| not_found(&id))?;
    if let Some(on) = enabled {
        settings::set(world, &validator.switch, &PrefValue::Bool(on)).map_err(|error| {
            let code = match error {
                settings::SettingError::NotFound(_) | settings::SettingError::NoProject => {
                    protocol::NOT_FOUND
                }
                settings::SettingError::Invalid(_) => protocol::INVALID_PARAMS,
                settings::SettingError::Write(_) => protocol::INTERNAL_ERROR,
            };
            RpcError::new(
                code,
                error.code(),
                error.message(),
                "the switch is the project setting `switch` of this validator's row",
            )
        })?;
    }
    Ok(row_json(world, &validator))
}

/// The agent method of extension validators, installed with the other extension methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.extension_validators",
            tool: "editor_extension_validators",
            description: "Lists the asset validators loaded extensions register (id, description, owning extension, the project switch setting and whether it is on), or switches one on or off by id. Switched-on validators run with the built-in validators after a save, on demand and before a commit, and their findings fill the Problems panel. The switch is the project setting <extension>.validate_<name>, written to Regia.toml's [extensions.settings.<extension>] (also in Project Settings and editor.extension_settings); it is not an undo step. Errors: extension_validator_not_found, no_project, extension_setting_write_failed.",
            params: &[
                ParamSchema {
                    name: "id",
                    kind: "string",
                    required: false,
                    description: "The validator (<extension>.<name>); without it, every validator is listed.",
                },
                ParamSchema {
                    name: "enabled",
                    kind: "boolean",
                    required: false,
                    description: "Switch the validator on or off for this project (needs id).",
                },
            ],
            result: "{ validators: [{ id, description, owner, extension, switch, enabled }] } or one such row",
            mutating: true,
            permission: Permission::EditScene,
        },
        extension_validators as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_of_a_validator_is_its_extension_setting() {
        assert_eq!(
            switch_key("hello_panel.file_names").as_deref(),
            Some("hello_panel.validate_file_names")
        );
        assert_eq!(switch_key("no_dot"), None);
        assert_eq!(switch_key(".x"), None);
        let setting = switch_setting("hello_panel.file_names", "Flags spaces.").expect("setting");
        assert_eq!(setting.scope, SettingScope::Project);
        assert_eq!(setting.default, PrefValue::Bool(true));
        assert_eq!(setting.extension(), "hello_panel");
        assert_eq!(setting.name(), "validate_file_names");
    }
}
