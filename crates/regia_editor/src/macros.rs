// SPDX-License-Identifier: MPL-2.0
//! Typed editor command macros (ADR-15264).
//!
//! A macro records a sequence of editor commands — each step is a command id (an `editor.*`
//! method name) plus its typed arguments — and replays them as **one** undo entry. Recording is
//! begun and ended with `record_start`/`record_stop` (agent methods `macro.record_start` and
//! `macro.record_stop`); between them, every mutating editor command that runs through the agent
//! dispatcher is captured by `record_request` (wired into the editor's request guard). A macro
//! is saved as a versioned RON asset under the project's `macros/` folder and run with
//! `macro.run { name }`, which wraps the steps in an undo transaction: if any step errors, the
//! whole replay is rolled back and the scene is left byte-identical to before the run.
//!
//! An entity id created by an earlier step is stored as a bind (`{"$bind": step, "$slot": n}`)
//! instead of the bits from the recording session. Replay fills the bind from the entities that
//! same step creates, in ascending id order, so a spawn followed by a property edit targets the
//! entity that spawn creates on this run. Ids of entities that already existed stay literal.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_agent::{LocalReply, call_local};
use regia_ecs::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::command::UndoStack;
use crate::viewport_agent::Handler;

/// The current `.macro.ron` format version (v1 is the first version).
pub const MACRO_FORMAT_VERSION: u32 = 1;

/// The project folder that holds saved macros.
pub const MACRO_DIR: &str = "macros";

/// The file suffix of a saved macro.
pub const MACRO_SUFFIX: &str = ".macro.ron";

/// One recorded step: a command id (an `editor.*` method name) and its typed arguments, exactly
/// the parameters that were issued when the command ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacroStep {
    /// The command id, e.g. `"editor.spawn"`.
    pub command: String,
    /// The typed arguments the command was issued with.
    pub args: Value,
}

/// One editable parameter promoted from a step's argument: at replay the caller may override the
/// recorded value with [`Macro::apply_overrides`], otherwise the recorded `default` is used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MacroParameter {
    /// The parameter name, unique within the macro.
    pub name: String,
    /// The index of the step whose argument this parameter edits.
    pub step: usize,
    /// The key of the argument within that step's `args` object.
    pub arg: String,
    /// The recorded value (the default when replaying without an override).
    pub default: Value,
}

/// A recorded editor-command macro (`.macro.ron`, format v1).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Macro {
    /// The format version (see [`MACRO_FORMAT_VERSION`]).
    pub format_version: u32,
    /// The macro's name (its file name under `macros/`).
    pub name: String,
    /// Editable parameters promoted from step arguments.
    #[serde(default)]
    pub parameters: Vec<MacroParameter>,
    /// The recorded steps, in replay order.
    pub steps: Vec<MacroStep>,
}

/// Errors loading, saving or validating a `.macro.ron`.
#[derive(Debug, thiserror::Error)]
pub enum MacroError {
    /// RON syntax or shape error.
    #[error("macro RON: {0}")]
    Ron(#[from] ron::error::SpannedError),
    /// RON write error.
    #[error("macro RON write: {0}")]
    RonWrite(#[from] ron::Error),
    /// The file is newer than this engine.
    #[error("macro format version {0} is unknown (current is {MACRO_FORMAT_VERSION})")]
    UnknownVersion(u32),
    /// The document is malformed.
    #[error("invalid macro: {0}")]
    Invalid(String),
    /// A disk read or write failed.
    #[error("macro file: {0}")]
    Io(String),
}

/// `from` versions of the registered migrations (none: v1 is the first version).
#[must_use]
pub fn macro_migration_sources() -> Vec<u32> {
    Vec::new()
}

/// The serde field-list fingerprint of the format (for `cargo xtask check-formats`). The open
/// `args: Value` payload is deliberately not fingerprinted: it holds arbitrary method parameters,
/// not a frozen schema.
#[must_use]
pub fn macro_schema_fingerprint() -> String {
    use regia_core::schema::{join_field_lists, serde_field_names};
    join_field_lists(&[
        serde_field_names::<Macro>(),
        serde_field_names::<MacroStep>(),
        serde_field_names::<MacroParameter>(),
    ])
}

impl Macro {
    /// Parses `.macro.ron` text: peeks the version (newer is rejected) and validates.
    ///
    /// # Errors
    ///
    /// Syntax errors, unknown versions, or a structurally invalid macro.
    pub fn from_ron_str(text: &str) -> Result<Self, MacroError> {
        let version = regia_core::version::peek_ron_version(text)
            .map_err(|e| MacroError::Invalid(format!("cannot read format_version: {e}")))?;
        if version > MACRO_FORMAT_VERSION {
            return Err(MacroError::UnknownVersion(version));
        }
        let mut mac: Macro = ron::from_str(text)?;
        mac.format_version = MACRO_FORMAT_VERSION;
        mac.validate()?;
        Ok(mac)
    }

    /// Serializes at the current version.
    ///
    /// # Errors
    ///
    /// Serialization failure.
    pub fn to_ron_string(&self) -> Result<String, MacroError> {
        let mut mac = self.clone();
        mac.format_version = MACRO_FORMAT_VERSION;
        let pretty = regia_core::ron_pretty();
        Ok(ron::ser::to_string_pretty(&mac, pretty)?)
    }

    /// Checks the name, the steps and the promoted parameters.
    ///
    /// # Errors
    ///
    /// A name that is not path-safe, an empty or whitespace step command, or a parameter whose
    /// name is empty or duplicated, whose step index is out of range, or whose argument key is
    /// not present in that step's arguments.
    pub fn validate(&self) -> Result<(), MacroError> {
        let bad = |m: String| Err(MacroError::Invalid(m));
        if !valid_name(&self.name) {
            return bad(
                "name must be 1..=64 characters of letters, digits, '-', '_' or '.', and must not \
                 contain '..'"
                    .into(),
            );
        }
        if self.steps.is_empty() {
            return bad("a macro needs at least one step".into());
        }
        for (i, step) in self.steps.iter().enumerate() {
            if step.command.trim().is_empty() {
                return bad(format!("step {i} has an empty command id"));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for parameter in &self.parameters {
            if parameter.name.trim().is_empty() || !seen.insert(parameter.name.as_str()) {
                return bad(format!(
                    "parameter name {:?} is empty or duplicated",
                    parameter.name
                ));
            }
            if parameter.step >= self.steps.len() {
                return bad(format!(
                    "parameter {:?} names step {} which does not exist",
                    parameter.name, parameter.step
                ));
            }
            let Some(args) = self
                .steps
                .get(parameter.step)
                .and_then(|step| step.args.as_object())
            else {
                return bad(format!(
                    "parameter {:?} names step {} which has no argument object",
                    parameter.name, parameter.step
                ));
            };
            if !args.contains_key(&parameter.arg) {
                return bad(format!(
                    "parameter {:?} names argument {:?} which is not in step {}",
                    parameter.name, parameter.arg, parameter.step
                ));
            }
        }
        Ok(())
    }

    /// Returns the steps with parameter overrides applied: for each parameter named in `overrides`
    /// the corresponding step argument is replaced; unlisted parameters keep their recorded
    /// default. An override for an unknown name is an error.
    ///
    /// # Errors
    ///
    /// An override names a parameter the macro does not declare.
    pub fn apply_overrides(
        &self,
        overrides: &serde_json::Map<String, Value>,
    ) -> Result<Vec<MacroStep>, MacroError> {
        let mut steps = self.steps.clone();
        for (name, value) in overrides {
            let parameter = self
                .parameters
                .iter()
                .find(|p| &p.name == name)
                .ok_or_else(|| MacroError::Invalid(format!("unknown parameter {name:?}")))?;
            let Some(step) = steps.get_mut(parameter.step) else {
                return Err(MacroError::Invalid(format!(
                    "parameter {name:?} names step {} which does not exist",
                    parameter.step
                )));
            };
            let Some(args) = step.args.as_object_mut() else {
                return Err(MacroError::Invalid(format!(
                    "parameter {name:?} names step {} which has no argument object",
                    parameter.step
                )));
            };
            if !args.contains_key(&parameter.arg) {
                return Err(MacroError::Invalid(format!(
                    "parameter {name:?} names argument {:?} which is not in step {}",
                    parameter.arg, parameter.step
                )));
            }
            args.insert(parameter.arg.clone(), value.clone());
        }
        Ok(steps)
    }
}

/// The in-progress recording. Present only while `record_start` has run and
/// `record_stop` has not.
#[derive(Resource, Debug)]
pub(crate) struct MacroRecorder {
    /// Whether a recording is open.
    pub(crate) active: bool,
    /// The macro's name.
    pub(crate) name: String,
    /// The recorded steps, in issue order.
    pub(crate) steps: Vec<MacroStep>,
    /// Entity ids created by earlier steps, `(step, bits)`, slots in ascending bit order.
    produced: Vec<(usize, u64)>,
    /// Entities present just before the previous recorded command. `None` before the first one.
    before_entities: Option<std::collections::BTreeSet<u64>>,
    /// Nested `macro.run` calls. Their steps are the macro, not new recording input.
    replay_depth: u32,
    /// Whether Delete commands become steps. An option, not a part of one recording.
    record_deletes: bool,
}

impl Default for MacroRecorder {
    fn default() -> Self {
        Self {
            active: false,
            name: String::new(),
            steps: Vec::new(),
            produced: Vec::new(),
            before_entities: None,
            replay_depth: 0,
            record_deletes: true,
        }
    }
}

/// Drops a finished recording and keeps a nested replay's depth and the Delete option.
fn clear_recording(recorder: &mut MacroRecorder) {
    *recorder = MacroRecorder {
        replay_depth: recorder.replay_depth,
        record_deletes: recorder.record_deletes,
        ..MacroRecorder::default()
    };
}

/// What asks the user where a macro goes: given the project's `macros/` folder and a suggested file
/// name, the chosen path, or `None` when the user cancels.
pub type AskMacroPath = dyn Fn(&Path, &str) -> Option<PathBuf> + Send + Sync;

/// The save dialog stopping a recording from the palette opens. The editor window installs it; a
/// world without it (headless) saves under the recording's own name.
#[derive(Resource, Clone)]
pub struct MacroSaveDialog(pub Arc<AskMacroPath>);

impl MacroSaveDialog {
    /// The operating system's save dialog.
    #[must_use]
    pub fn native() -> Self {
        Self(Arc::new(|folder, file_name| {
            crate::file_dialog::FileDialog::new()
                .set_title("Save macro")
                .add_filter("Regia Engine macro", &["ron"])
                .set_directory(folder)
                .set_file_name(file_name)
                .save_file()
        }))
    }
}

/// Commands that must not be recorded (the macro methods themselves, and undo/redo navigation,
/// which would corrupt the recorded sequence).
const RECORD_EXCLUDED: &[&str] = &[
    "macro.record_start",
    "macro.record_stop",
    "macro.run",
    "macro.list",
    "editor.undo",
    "editor.redo",
    "editor.undo_to",
    "editor.history_jump",
    "editor.transaction_begin",
    "editor.transaction_commit",
    "editor.transaction_abort",
    // These replace the world or step another history. The replay transaction refuses them, so
    // recording one would save a macro that always rolls back.
    "editor.open_level",
    "editor.open_project",
    "editor.new_project",
    "editor.open_prefab",
    "editor.close_prefab",
    "editor.placed_edit",
    "editor.recovery_restore",
    "editor.tables_panel_undo",
    "editor.vehicle_tuning_undo",
    "editor.vehicle_tuning_redo",
];

/// Argument keys whose number is an entity id. A component field with another name is left alone.
const ENTITY_KEYS: &[&str] = &["entity", "parent", "into", "from", "source"];

/// `true` when this call must not become a step.
fn recording_skips(method: &str, params: &Value) -> bool {
    if RECORD_EXCLUDED.contains(&method) {
        return true;
    }
    match method {
        "editor.history_markers" => params.get("action").and_then(Value::as_str) == Some("restore"),
        // The recorder's own palette commands are no more a step than its methods are.
        "editor.command" => params.get("run").and_then(Value::as_str).is_some_and(|id| {
            id.starts_with("macro.") || matches!(id, "file.new_level" | "file.new_level_discard")
        }),
        "editor.menu_invoke" => params
            .get("path")
            .and_then(Value::as_str)
            .is_some_and(|path| path.starts_with("File/Recent/")),
        _ => false,
    }
}

/// Whether this call is a Delete command: a method whose action is `delete`, `delete_<what>` or
/// `<what>_delete`, or the menu's or the palette's Delete.
fn is_delete(method: &str, params: &Value) -> bool {
    let named = |key: &str| params.get(key).and_then(Value::as_str);
    match method {
        "editor.command" => named("run") == Some("outliner.delete"),
        "editor.menu_invoke" => named("path").is_some_and(|path| path.ends_with("/Delete")),
        _ => {
            let action = method.rsplit('.').next().unwrap_or(method);
            action == "delete" || action.starts_with("delete_") || action.ends_with("_delete")
        }
    }
}

/// User-visible entity ids currently in the world, in ascending bit order.
///
/// Editor bookkeeping entities carry no name, guid, or transform, and they are not slots.
/// A command can allocate them on one run and not on the next, for example once a replay
/// transaction is already open.
fn entity_bits(world: &World) -> std::collections::BTreeSet<u64> {
    let ids: Vec<Entity> = world.iter_entities().map(|entity| entity.id()).collect();
    ids.into_iter()
        .filter(|entity| crate::visibility::is_user_entity(world, *entity))
        .map(Entity::to_bits)
        .collect()
}

/// A JSON object that names a step's created entity (`$bind` step index, `$slot` in ascending id order).
fn is_bind_object(map: &serde_json::Map<String, Value>) -> bool {
    map.len() == 2 && map.contains_key("$bind") && map.contains_key("$slot")
}

/// The `(step, slot)` of a produced entity id, if an earlier step created it.
fn bind_slot(produced: &[(usize, u64)], bits: u64) -> Option<(usize, usize)> {
    let step = produced.iter().find(|(_, id)| *id == bits)?.0;
    let slot = produced
        .iter()
        .filter(|(candidate, _)| *candidate == step)
        .position(|(_, id)| *id == bits)?;
    Some((step, slot))
}

/// Rewrites entity ids created by earlier steps into binds. Other numbers stay as recorded.
fn rewrite_binds(value: &mut Value, produced: &[(usize, u64)]) {
    match value {
        Value::Array(items) => {
            for item in items {
                rewrite_binds(item, produced);
            }
        }
        Value::Object(map) => {
            if is_bind_object(map) {
                return;
            }
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                let Some(child) = map.get_mut(&key) else {
                    continue;
                };
                if key == "entities" {
                    if let Value::Array(items) = child {
                        for item in items {
                            rewrite_entity_scalar(item, produced);
                        }
                    } else {
                        rewrite_binds(child, produced);
                    }
                } else if ENTITY_KEYS.contains(&key.as_str()) {
                    rewrite_entity_scalar(child, produced);
                } else {
                    rewrite_binds(child, produced);
                }
            }
        }
        _ => {}
    }
}

/// Rewrites one entity-id value when it was created by an earlier step.
fn rewrite_entity_scalar(value: &mut Value, produced: &[(usize, u64)]) {
    if value.as_object().is_some_and(is_bind_object) {
        return;
    }
    let Some(bits) = value.as_u64() else {
        rewrite_binds(value, produced);
        return;
    };
    if let Some((step, slot)) = bind_slot(produced, bits) {
        *value = json!({ "$bind": step, "$slot": slot });
    }
}

/// Replaces binds with the entity ids this replay's earlier steps created.
fn resolve_binds(value: &mut Value, created: &[Vec<u64>]) -> Result<(), RpcError> {
    let bind = value.as_object().and_then(|map| {
        is_bind_object(map).then(|| {
            (
                map.get("$bind").and_then(Value::as_u64),
                map.get("$slot").and_then(Value::as_u64),
            )
        })
    });
    if let Some((step, slot)) = bind {
        let (Some(step), Some(slot)) = (
            step.and_then(|n| usize::try_from(n).ok()),
            slot.and_then(|n| usize::try_from(n).ok()),
        ) else {
            return Err(bind_error("a step bind is not a step and slot index"));
        };
        let Some(id) = created.get(step).and_then(|row| row.get(slot)).copied() else {
            return Err(bind_error(format!(
                "step {step} did not create an entity in slot {slot}"
            )));
        };
        *value = json!(id);
        return Ok(());
    }
    match value {
        Value::Array(items) => {
            for item in items {
                resolve_binds(item, created)?;
            }
        }
        Value::Object(map) => {
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                if let Some(child) = map.get_mut(&key) {
                    resolve_binds(child, created)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// `macro_bind_missing`: a replay step named an entity an earlier step did not create.
fn bind_error(message: impl Into<String>) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
        data.insert("reason".into(), json!("macro_bind_missing"));
    }
    error
}

/// Entities in `after` that were not in `before`, ascending.
fn created_ids(
    before: &std::collections::BTreeSet<u64>,
    after: &std::collections::BTreeSet<u64>,
) -> Vec<u64> {
    after.difference(before).copied().collect()
}

/// Attributes entities created since the previous snapshot to the last recorded step.
fn note_created(recorder: &mut MacroRecorder, now: &std::collections::BTreeSet<u64>) {
    if recorder.steps.is_empty() {
        return;
    }
    let fresh: Vec<u64> = recorder
        .before_entities
        .as_ref()
        .map(|before| now.difference(before).copied().collect())
        .unwrap_or_default();
    if recorder.before_entities.is_none() {
        return;
    }
    let step = recorder.steps.len() - 1;
    for id in fresh {
        recorder.produced.push((step, id));
    }
}

/// Captures `method`/`params` as a step while a recording is open. Called from the editor's
/// request guard before each request runs, so the recorded step is exactly what the dispatcher
/// will execute. Entity ids created by an earlier recorded command are stored as binds.
/// A skipped command (undo, or a call that replaces the world) notes those creations and then
/// closes the window, so entities that the skipped command itself creates are not bound later.
pub(crate) fn record_request(world: &mut World, method: &str, params: &Value, mutating: bool) {
    if !mutating {
        return;
    }
    let recording = world
        .get_resource::<MacroRecorder>()
        .is_some_and(|recorder| recorder.active && recorder.replay_depth == 0);
    if !recording {
        return;
    }
    let now = entity_bits(world);
    let Some(mut recorder) = world.get_resource_mut::<MacroRecorder>() else {
        return;
    };
    note_created(&mut recorder, &now);
    if recording_skips(method, params) || (!recorder.record_deletes && is_delete(method, params)) {
        recorder.before_entities = None;
        return;
    }
    let mut args = params.clone();
    rewrite_binds(&mut args, &recorder.produced);
    recorder.steps.push(MacroStep {
        command: method.to_string(),
        args,
    });
    recorder.before_entities = Some(now);
}

/// The project root the editor runs in, if a project is open.
fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
}

/// The on-disk path of the macro named `name`, under the project's `macros/` folder.
fn macro_path(world: &World, name: &str) -> Option<PathBuf> {
    project_root(world).map(|root| root.join(MACRO_DIR).join(format!("{name}{MACRO_SUFFIX}")))
}

/// Loads the macro named `name` from the project's `macros/` folder.
fn load_macro(world: &World, name: &str) -> Result<Macro, MacroError> {
    let path = macro_path(world, name).ok_or_else(|| MacroError::Io("no project is open".to_string()))?;
    let text =
        std::fs::read_to_string(&path).map_err(|e| MacroError::Io(format!("{}: {e}", path.display())))?;
    Macro::from_ron_str(&text)
}

/// Writes `mac` to its project file atomically (temp file + rename), creating the folder.
fn save_macro(world: &World, mac: &Macro) -> Result<(), MacroError> {
    if !valid_name(&mac.name) {
        return Err(MacroError::Invalid(
            "name must be 1..=64 characters of letters, digits, '-', '_' or '.', and must not contain '..'"
                .into(),
        ));
    }
    let path =
        macro_path(world, &mac.name).ok_or_else(|| MacroError::Io("no project is open".to_string()))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| MacroError::Io(format!("cannot create {}: {e}", dir.display())))?;
    }
    let text = mac.to_ron_string()?;
    crate::atomic_write::write_atomic(&path, text.as_bytes()).map_err(MacroError::Io)
}

/// Lists the saved macros (their names) under the project's `macros/` folder.
fn list_macros(world: &World) -> Result<Vec<String>, MacroError> {
    let Some(root) = project_root(world) else {
        return Ok(Vec::new());
    };
    let dir = root.join(MACRO_DIR);
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(Vec::new()),
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("ron") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(name) = stem.strip_suffix(".macro") {
            names.push(name.to_string());
        }
    }
    names.sort();
    Ok(names)
}

/// A name is a valid macro name when it is nonempty, path-safe, and cannot leave `macros/`.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.contains("..")
        && !name.starts_with('.')
        && !name.ends_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `macro.record_start`.
fn record_start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params("`name` (a nonempty macro name) is required"))?;
    if !valid_name(&name) {
        return Err(RpcError::invalid_params(
            "`name` must be 1..=64 characters of letters, digits, '-', '_' or '.', and must not contain '..'",
        ));
    }
    let record_deletes = record_deletes_param(params)?;
    let mut recorder = world.get_resource_or_insert_with(MacroRecorder::default);
    if recorder.active {
        return Err(RpcError::invalid_params(
            "a macro recording is already in progress; end it with macro.record_stop",
        ));
    }
    clear_recording(&mut recorder);
    recorder.active = true;
    recorder.name = name;
    if let Some(on) = record_deletes {
        recorder.record_deletes = on;
    }
    Ok(json!({
        "recording": recorder.name,
        "steps": 0,
        "record_deletes": recorder.record_deletes,
    }))
}

/// The optional `record_deletes` parameter.
fn record_deletes_param(params: &Value) -> Result<Option<bool>, RpcError> {
    match params.get("record_deletes") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_bool()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params("`record_deletes` must be a boolean")),
    }
}

/// `macro.record_options`.
fn record_options(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let record_deletes = record_deletes_param(params)?;
    let mut recorder = world.get_resource_or_insert_with(MacroRecorder::default);
    if let Some(on) = record_deletes {
        recorder.record_deletes = on;
    }
    Ok(json!({
        "recording": recorder.active.then(|| recorder.name.clone()),
        "steps": recorder.steps.len(),
        "record_deletes": recorder.record_deletes,
    }))
}

/// Parses the optional `parameters` array of `macro.record_stop` into promoted parameters.
fn parse_parameters(steps: &[MacroStep], params: &Value) -> Result<Vec<MacroParameter>, RpcError> {
    let Some(list) = params.get("parameters") else {
        return Ok(Vec::new());
    };
    let list = list
        .as_array()
        .ok_or_else(|| RpcError::invalid_params("`parameters` must be an array of { name, step, arg }"))?;
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (i, entry) in list.iter().enumerate() {
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| RpcError::invalid_params(format!("parameters[{i}].name is required")))?;
        let step = entry
            .get("step")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| RpcError::invalid_params(format!("parameters[{i}].step is required")))?;
        let arg = entry
            .get("arg")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| RpcError::invalid_params(format!("parameters[{i}].arg is required")))?;
        if !seen.insert(name.clone()) {
            return Err(RpcError::invalid_params(format!(
                "parameter {name:?} is listed twice"
            )));
        }
        let default = steps
            .get(step)
            .and_then(|s| s.args.as_object())
            .and_then(|args| args.get(&arg))
            .cloned()
            .ok_or_else(|| {
                RpcError::invalid_params(format!("step {step} has no argument {arg:?} to promote"))
            })?;
        out.push(MacroParameter {
            name,
            step,
            arg,
            default,
        });
    }
    Ok(out)
}

/// `macro.record_stop`. A refusal leaves the recording open so the caller can correct it.
fn record_stop(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (name, steps) = {
        let Some(recorder) = world.get_resource::<MacroRecorder>() else {
            return Err(RpcError::invalid_params("no macro recording is in progress"));
        };
        if !recorder.active {
            return Err(RpcError::invalid_params("no macro recording is in progress"));
        }
        if recorder.steps.is_empty() {
            return Err(RpcError::invalid_params(
                "the recording captured no commands; run editor commands between record_start and record_stop",
            ));
        }
        (recorder.name.clone(), recorder.steps.clone())
    };
    let name = match params.get("name") {
        None | Some(Value::Null) => name,
        Some(value) => value
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| RpcError::invalid_params("`name` must be a string"))?,
    };
    let parameters = parse_parameters(&steps, params)?;
    let save = params.get("save").and_then(Value::as_bool).unwrap_or(true);
    let mac = Macro {
        format_version: MACRO_FORMAT_VERSION,
        name: name.clone(),
        parameters,
        steps: steps.clone(),
    };
    if let Err(err) = mac.validate() {
        return Err(RpcError::invalid_params(err.to_string()));
    }
    if save {
        save_macro(world, &mac).map_err(|err| RpcError::internal(format!("cannot save macro: {err}")))?;
    }
    if let Some(mut recorder) = world.get_resource_mut::<MacroRecorder>() {
        clear_recording(&mut recorder);
    }
    Ok(json!({
        "name": name,
        "steps": steps.len(),
        "saved": save,
    }))
}

/// The summary rows `macro.run` reports for a dry run (the stored arguments, binds included).
fn step_summaries(steps: &[MacroStep]) -> Vec<Value> {
    steps
        .iter()
        .map(|step| json!({ "command": step.command, "args": step.args }))
        .collect()
}

/// Counts one nested replay so its steps are not appended to an open recording.
fn bump_replay(world: &mut World, delta: i32) {
    if let Some(mut recorder) = world.get_resource_mut::<MacroRecorder>() {
        recorder.replay_depth = recorder.replay_depth.saturating_add_signed(delta);
    }
}

/// Aborts the open replay transaction. The scene returns to the state before the run.
fn abort_replay(world: &mut World) {
    let _ = crate::command::with_stack(world, |world, stack| stack.transaction_abort(world));
}

/// Replays `steps` as one undo entry, rolling back everything if any step errors.
fn replay(world: &mut World, label: &str, steps: &[MacroStep]) -> Result<usize, RpcError> {
    bump_replay(world, 1);
    // A panic between the steps ends the replay like a failed step: rolled back, depth restored.
    let result = crate::command::guarded(world, label, |world| replay_steps(world, label, steps));
    bump_replay(world, -1);
    result.unwrap_or_else(|failure| Err(crate::command::panicked_rpc(&failure)))
}

/// The body of [`replay`]. The caller holds the replay depth.
fn replay_steps(world: &mut World, label: &str, steps: &[MacroStep]) -> Result<usize, RpcError> {
    // Such a step would close or nest the replay's own transaction, or replace the world under it.
    // A recording never holds one, but a hand-written file can.
    if let Some((index, step)) = steps
        .iter()
        .enumerate()
        .find(|(_, step)| recording_skips(&step.command, &step.args))
    {
        return Err(RpcError::invalid_params(format!(
            "step {index} ({}) cannot run inside a macro",
            step.command
        )));
    }
    // The stack stays in the world on every path: an error here must not lose the user's history.
    world
        .get_resource_or_insert_with(UndoStack::new)
        .transaction_begin(label)
        .map_err(crate::undo_agent::history_error)?;
    let mut created: Vec<Vec<u64>> = Vec::with_capacity(steps.len());
    for step in steps {
        let mut args = step.args.clone();
        if let Err(error) = resolve_binds(&mut args, &created) {
            abort_replay(world);
            return Err(error);
        }
        let before = entity_bits(world);
        match call_local(world, &step.command, args, Some("macro")) {
            LocalReply::Done(Ok(_)) => {
                created.push(created_ids(&before, &entity_bits(world)));
            }
            LocalReply::Done(Err(error)) => {
                abort_replay(world);
                let mut error = error;
                if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
                    data.insert("reason".into(), json!("macro_step_failed"));
                    data.insert("step".into(), json!(step.command));
                }
                return Err(error);
            }
            LocalReply::Pending(_) => {
                abort_replay(world);
                return Err(RpcError::internal(format!(
                    "step {} deferred its answer; editor commands must answer at once",
                    step.command
                )));
            }
        }
    }
    let mut stack = world.get_resource_or_insert_with(UndoStack::new);
    stack
        .transaction_commit()
        .map_err(crate::undo_agent::history_error)?;
    Ok(stack.undo_depth())
}

/// `macro.run`.
fn run_macro(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params("`name` (a saved macro) is required"))?;
    if !valid_name(&name) {
        return Err(RpcError::invalid_params(
            "`name` must be 1..=64 characters of letters, digits, '-', '_' or '.', and must not contain '..'",
        ));
    }
    let dry_run = params.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let mac = load_macro(world, &name)
        .map_err(|err| RpcError::not_found(err.to_string(), "macro.list shows the saved macros"))?;
    let overrides: serde_json::Map<String, Value> = match params.get("parameters") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`parameters` must be an object of name: value",
            ));
        }
    };
    let steps = mac
        .apply_overrides(&overrides)
        .map_err(|err| RpcError::invalid_params(err.to_string()))?;
    if dry_run {
        return Ok(json!({
            "name": name,
            "dry_run": true,
            "steps": step_summaries(&steps),
        }));
    }
    let depth = replay(world, &format!("Run macro {name}"), &steps)?;
    Ok(json!({ "name": name, "steps": steps.len(), "undoable": depth }))
}

/// `macro.list`.
fn list(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let names = list_macros(world).map_err(|err| RpcError::internal(err.to_string()))?;
    Ok(json!({ "macros": names }))
}

/// The macro agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "macro.record_start",
                tool: "macro_record_start",
                description: "Begin recording a typed macro; subsequent mutating editor commands become its steps until macro.record_stop.",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: true,
                        description: "The macro's name (1..=64 path-safe characters; its file name under macros/).",
                    },
                    ParamSchema {
                        name: "record_deletes",
                        kind: "boolean",
                        required: false,
                        description: "Whether Delete commands become steps (default: the recorder's current option, on at first).",
                    },
                ],
                result: "{ recording, steps, record_deletes }",
                mutating: false,
                permission: Permission::Read,
            },
            record_start as Handler,
        ),
        (
            MethodSchema {
                name: "macro.record_options",
                tool: "macro_record_options",
                description: "Read or set the macro recorder's options, also during a recording. With record_deletes off, a Delete command still runs and does not become a step.",
                params: &[ParamSchema {
                    name: "record_deletes",
                    kind: "boolean",
                    required: false,
                    description: "Whether Delete commands become steps. Omit it to read the option.",
                }],
                result: "{ recording: name | null, steps, record_deletes }",
                mutating: false,
                permission: Permission::Read,
            },
            record_options as Handler,
        ),
        (
            MethodSchema {
                name: "macro.record_stop",
                tool: "macro_record_stop",
                description: "End the recording, promote chosen step arguments to editable parameters, and save the macro as a project asset.",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: false,
                        description: "The name to save under (default: the one the recording was started with).",
                    },
                    ParamSchema {
                        name: "save",
                        kind: "boolean",
                        required: false,
                        description: "Whether to write the macro file (default true).",
                    },
                    ParamSchema {
                        name: "parameters",
                        kind: "array",
                        required: false,
                        description: "Arguments to promote to editable parameters: [{ name, step, arg }].",
                    },
                ],
                result: "{ name, steps, saved }",
                mutating: true,
                permission: Permission::EditScene,
            },
            record_stop as Handler,
        ),
        (
            MethodSchema {
                name: "macro.run",
                tool: "macro_run",
                description: "Replay a saved macro as one undo entry; if any step errors the whole replay is rolled back. dry_run validates and lists the steps without applying.",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: true,
                        description: "The saved macro's name.",
                    },
                    ParamSchema {
                        name: "dry_run",
                        kind: "boolean",
                        required: false,
                        description: "Return the planned steps without applying them (default false).",
                    },
                    ParamSchema {
                        name: "parameters",
                        kind: "object",
                        required: false,
                        description: "Overrides for promoted parameters: { name: value }.",
                    },
                ],
                result: "{ name, steps, undoable } or { name, dry_run, steps: [{ command, args }] }",
                mutating: true,
                permission: Permission::EditScene,
            },
            run_macro as Handler,
        ),
        (
            MethodSchema {
                name: "macro.list",
                tool: "macro_list",
                description: "The names of the macros saved in the project.",
                params: &[],
                result: "{ macros: [name] }",
                mutating: false,
                permission: Permission::Read,
            },
            list as Handler,
        ),
    ]
}

/// The name a recording started from the palette has until the save dialog gives it another.
const DEFAULT_NAME: &str = "Macro";

/// Runs the palette's `macro.toggle_record` command and returns a status line. Stopping asks for
/// the file with the [`MacroSaveDialog`], if the world has one.
pub fn toggle_record(world: &mut World) -> String {
    toggle_record_with(world, true)
}

/// [`toggle_record`]; with `ask` off (an agent's call, which nobody may be there to answer) the
/// macro keeps the recording's own name.
pub(crate) fn toggle_record_with(world: &mut World, ask: bool) -> String {
    let mut recorder = world.get_resource_or_insert_with(MacroRecorder::default);
    if !recorder.active {
        clear_recording(&mut recorder);
        recorder.active = true;
        recorder.name = DEFAULT_NAME.to_string();
        return "Recording macro (run macro.toggle_record to stop)".to_string();
    }
    let (name, steps) = (recorder.name.clone(), recorder.steps.clone());
    if steps.is_empty() {
        clear_recording(&mut recorder);
        return format!("Macro recording of {name} discarded (no commands)");
    }
    let count = steps.len();
    let dialog = if ask {
        world.get_resource::<MacroSaveDialog>().cloned()
    } else {
        None
    };
    let name = match dialog {
        None => name,
        Some(dialog) => match ask_name(world, &dialog, &name) {
            Ok(Some(name)) => name,
            Ok(None) => return format!("Macro not saved; still recording ({count} steps)"),
            Err(err) => return format!("Could not save the macro, still recording: {err}"),
        },
    };
    let mac = Macro {
        format_version: MACRO_FORMAT_VERSION,
        name: name.clone(),
        parameters: Vec::new(),
        steps,
    };
    match save_macro(world, &mac) {
        Ok(()) => {
            if let Some(mut recorder) = world.get_resource_mut::<MacroRecorder>() {
                clear_recording(&mut recorder);
            }
            format!("Saved macro {name}")
        }
        // The steps stay in the recorder so the next toggle can try the save again.
        Err(err) => format!("Could not save macro {name}: {err}"),
    }
}

/// Opens the save dialog in the project's `macros/` folder; the name of the file chosen, or `None`
/// when the user cancels.
fn ask_name(world: &World, dialog: &MacroSaveDialog, suggested: &str) -> Result<Option<String>, MacroError> {
    let root = project_root(world).ok_or_else(|| MacroError::Io("no project is open".to_string()))?;
    let folder = root.join(MACRO_DIR);
    // A dialog cannot start in a folder that is not there.
    std::fs::create_dir_all(&folder)
        .map_err(|e| MacroError::Io(format!("cannot create {}: {e}", folder.display())))?;
    match (dialog.0)(&folder, &format!("{suggested}{MACRO_SUFFIX}")) {
        Some(path) => name_from_path(&folder, &path).map(Some),
        None => Ok(None),
    }
}

/// The macro name a file chosen in the save dialog stands for. `.macro.ron` may be left off, in
/// whole or in part.
fn name_from_path(folder: &Path, chosen: &Path) -> Result<String, MacroError> {
    let real = |path: &Path| path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if chosen.parent().map(real) != Some(real(folder)) {
        return Err(MacroError::Invalid(format!(
            "a macro is saved in the project's {MACRO_DIR}/ folder, not in another one"
        )));
    }
    let file = chosen
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let name = file.strip_suffix(".ron").unwrap_or(file);
    let name = name.strip_suffix(".macro").unwrap_or(name);
    if !valid_name(name) {
        return Err(MacroError::Invalid(format!(
            "{file:?} is not a macro name: use 1..=64 letters, digits, '-', '_' or '.'"
        )));
    }
    let full = format!("{name}{MACRO_SUFFIX}");
    // The dialog asked about replacing the file it was given, not the one the full suffix names.
    if file != full && folder.join(&full).exists() {
        return Err(MacroError::Invalid(format!(
            "{full} already exists; choose that file to replace it"
        )));
    }
    Ok(name.to_owned())
}

/// Runs the palette's `macro.discard_recording` command and returns a status line.
pub(crate) fn discard_recording(world: &mut World) -> String {
    match world.get_resource_mut::<MacroRecorder>() {
        Some(mut recorder) if recorder.active => {
            let steps = recorder.steps.len();
            clear_recording(&mut recorder);
            format!("Macro recording discarded ({steps} steps)")
        }
        _ => "No macro recording to discard".to_string(),
    }
}

/// Runs the palette's `macro.toggle_record_deletes` command and returns a status line.
pub(crate) fn toggle_record_deletes(world: &mut World) -> String {
    let mut recorder = world.get_resource_or_insert_with(MacroRecorder::default);
    recorder.record_deletes = !recorder.record_deletes;
    if recorder.record_deletes {
        "Macros record Delete commands".to_string()
    } else {
        "Macros leave Delete commands out".to_string()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    /// A reflected marker component the tests edit through `editor.*` commands.
    #[derive(Component, regia_ecs::reflect::Reflect, Clone, Debug, Default, PartialEq)]
    #[reflect(Component, Default)]
    struct Marker {
        value: f32,
    }

    /// An app with the editor's agent methods installed and a scratch project root.
    fn app(root: &Path) -> regia_app::App {
        let mut app = regia_app::App::new();
        app.register_type::<Marker>();
        let world = app.world_mut();
        world.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(root.to_path_buf()),
        });
        world.insert_resource(regia_agent::AgentPermissions {
            config: regia_agent::AgentConfig::default(),
            source: None,
        });
        world.init_resource::<UndoStack>();
        world.init_resource::<regia_app::prelude::Time>();
        crate::agent_ext::install(world);
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        app
    }

    fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
        match call_local(world, method, params, Some("macro-test")) {
            LocalReply::Done(result) => result,
            LocalReply::Pending(_) => panic!("{method} answers at once"),
        }
    }

    fn ok(world: &mut World, method: &str, params: Value) -> Value {
        call(world, method, params.clone()).unwrap_or_else(|e| panic!("{method} {params}: {e:?}"))
    }

    /// Spawns a marker entity directly and returns its id.
    fn spawn_marker(world: &mut World, value: f32) -> Entity {
        world.spawn(Marker { value }).id()
    }

    /// `editor.set_property` on the marker's `value` field.
    fn set_value(world: &mut World, entity: Entity, value: f32) {
        ok(
            world,
            "editor.set_property",
            json!({ "entity": entity.to_bits(), "component": "Marker", "path": "value", "value": value }),
        );
    }

    /// The marker value on `entity`.
    fn marker_value(world: &World, entity: Entity) -> f32 {
        world.get::<Marker>(entity).unwrap().value
    }

    #[test]
    fn round_trip_preserves_a_macro() {
        let mac = Macro {
            format_version: MACRO_FORMAT_VERSION,
            name: "demo".into(),
            parameters: vec![MacroParameter {
                name: "height".into(),
                step: 0,
                arg: "translation".into(),
                default: json!([0.0, 1.0, 0.0]),
            }],
            steps: vec![MacroStep {
                command: "editor.spawn".into(),
                args: json!({ "name": "A", "translation": [0.0, 1.0, 0.0] }),
            }],
        };
        let text = mac.to_ron_string().unwrap();
        assert_eq!(text, mac.to_ron_string().unwrap(), "RON text is deterministic");
        let back = Macro::from_ron_str(&text).unwrap();
        assert_eq!(back, mac);
    }

    #[test]
    fn a_newer_version_is_refused() {
        let text = "(format_version: 2, name: \"x\", parameters: [], steps: [])";
        let err = Macro::from_ron_str(text).unwrap_err();
        assert!(matches!(err, MacroError::UnknownVersion(2)));
    }

    #[test]
    fn record_and_replay_equals_manual_run() {
        let root = regia_test_utils::unique_temp_dir("macro_replay");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        // Record two edits of the same field.
        ok(w, "macro.record_start", json!({ "name": "set_twice" }));
        set_value(w, entity, 2.0);
        set_value(w, entity, 3.0);
        ok(w, "macro.record_stop", json!({}));
        assert_eq!(marker_value(w, entity), 3.0);
        let saved = Macro::from_ron_str(
            &std::fs::read_to_string(root.join(MACRO_DIR).join("set_twice.macro.ron")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            saved.steps[0].args["entity"],
            json!(entity.to_bits()),
            "an entity that already existed stays a literal id"
        );

        // Undo the manual run back to the recorded start (1.0).
        let mut stack = w.remove_resource::<UndoStack>().unwrap_or_default();
        while stack.undo(w) {}
        w.insert_resource(stack);
        assert_eq!(marker_value(w, entity), 1.0);

        // Replay: the same edits, as one entry.
        ok(w, "macro.run", json!({ "name": "set_twice" }));
        assert_eq!(marker_value(w, entity), 3.0);

        // One undo reverts the whole macro.
        let mut stack = w.remove_resource::<UndoStack>().unwrap_or_default();
        assert!(stack.undo(w));
        w.insert_resource(stack);
        assert_eq!(marker_value(w, entity), 1.0);
    }

    #[test]
    fn a_failing_middle_step_rolls_back_the_whole_replay() {
        let root = regia_test_utils::unique_temp_dir("macro_rollback");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 5.0);

        // A macro whose first step edits the marker and whose second step fails (deleting a
        // nonexistent entity) must leave the marker byte-identical.
        let mac = Macro {
            format_version: MACRO_FORMAT_VERSION,
            name: "fails_midway".into(),
            parameters: Vec::new(),
            steps: vec![
                MacroStep {
                    command: "editor.set_property".into(),
                    args: json!({ "entity": entity.to_bits(), "component": "Marker", "path": "value", "value": 9.0 }),
                },
                MacroStep {
                    command: "editor.delete".into(),
                    args: json!({ "entities": [u64::MAX] }),
                },
            ],
        };
        let dir = root.join(MACRO_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fails_midway.macro.ron"), mac.to_ron_string().unwrap()).unwrap();

        let err = call(w, "macro.run", json!({ "name": "fails_midway" })).unwrap_err();
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("reason")).cloned(),
            Some(json!("macro_step_failed"))
        );
        assert_eq!(
            marker_value(w, entity),
            5.0,
            "the failed replay rolled back the first step"
        );
    }

    /// Writes a hand-made macro named `name` into the project.
    fn write_macro(root: &Path, name: &str, steps: Vec<MacroStep>) {
        let mac = Macro {
            format_version: MACRO_FORMAT_VERSION,
            name: name.into(),
            parameters: Vec::new(),
            steps,
        };
        let dir = root.join(MACRO_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{name}{MACRO_SUFFIX}")),
            mac.to_ron_string().unwrap(),
        )
        .unwrap();
    }

    /// The `editor.set_property` step that writes `value` to the marker on `entity`.
    fn set_step(entity: Entity, value: f32) -> MacroStep {
        MacroStep {
            command: "editor.set_property".into(),
            args: json!({ "entity": entity.to_bits(), "component": "Marker", "path": "value", "value": value }),
        }
    }

    #[test]
    fn a_run_inside_an_open_transaction_is_refused_and_keeps_the_history() {
        let root = regia_test_utils::unique_temp_dir("macro_open_transaction");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        set_value(w, entity, 2.0);
        write_macro(&root, "nine", vec![set_step(entity, 9.0)]);

        ok(w, "editor.transaction_begin", json!({ "label": "mine" }));
        set_value(w, entity, 3.0);
        call(w, "macro.run", json!({ "name": "nine" })).unwrap_err();
        assert_eq!(marker_value(w, entity), 3.0, "the refused run applied nothing");
        ok(w, "editor.transaction_commit", json!({}));
        assert_eq!(
            w.resource::<UndoStack>().undo_depth(),
            2,
            "the earlier edit and the open transaction both survive"
        );
        undo_all(w);
        assert_eq!(marker_value(w, entity), 1.0);
    }

    #[test]
    fn a_step_that_would_break_the_replay_transaction_is_refused_before_anything_runs() {
        let root = regia_test_utils::unique_temp_dir("macro_nested");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        set_value(w, entity, 2.0);
        write_macro(&root, "inner", vec![set_step(entity, 7.0)]);
        for (command, args) in [
            ("macro.run", json!({ "name": "inner" })),
            ("editor.transaction_begin", json!({ "label": "x" })),
            ("editor.transaction_commit", json!({})),
            ("editor.transaction_abort", json!({})),
            ("editor.history_markers", json!({ "action": "restore" })),
        ] {
            write_macro(
                &root,
                "outer",
                vec![
                    set_step(entity, 9.0),
                    MacroStep {
                        command: command.into(),
                        args,
                    },
                ],
            );
            let err = call(w, "macro.run", json!({ "name": "outer" })).unwrap_err();
            assert!(err.message.contains(command), "{command}: {}", err.message);
            assert_eq!(marker_value(w, entity), 2.0, "{command} left the scene alone");
            let stack = w.resource::<UndoStack>();
            assert_eq!(stack.undo_depth(), 1, "{command} kept the history");
            assert!(stack.transaction_label().is_none(), "{command} left nothing open");
        }
    }

    /// A step that panics ends the replay like a failed one: the scene, the undo history and the
    /// recorder are as they were, and the next edit is an ordinary step.
    #[test]
    fn a_panicking_step_rolls_back_the_whole_replay() {
        fn panics(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
            for mut marker in world.query::<&mut Marker>().iter_mut(world) {
                marker.value += 1.0;
            }
            panic!("the step failed on purpose");
        }
        let _lock = crate::crash_reports::tests::lock();
        let root = regia_test_utils::unique_temp_dir("macro_panic");
        let mut app = app(&root);
        let w = app.world_mut();
        w.resource_mut::<regia_agent::extension::AgentExtension>()
            .register(
                MethodSchema {
                    name: "editor.test_panics",
                    tool: "",
                    description: "Panics.",
                    params: &[],
                    result: "{}",
                    mutating: true,
                    permission: Permission::EditScene,
                },
                panics,
            );
        let entity = spawn_marker(w, 5.0);
        let steps = [
            MacroStep {
                command: "editor.set_property".into(),
                args: json!({ "entity": entity.to_bits(), "component": "Marker", "path": "value", "value": 9.0 }),
            },
            MacroStep {
                command: "editor.test_panics".into(),
                args: json!({}),
            },
        ];
        let err = replay(w, "panics", &steps).unwrap_err();
        assert_eq!(
            err.data.as_ref().and_then(|data| data.get("step")),
            Some(&json!("editor.test_panics")),
            "{err:?}"
        );
        assert_eq!(marker_value(w, entity), 5.0);
        assert_eq!(w.resource::<UndoStack>().undo_depth(), 0);
        assert_eq!(w.get_resource::<MacroRecorder>().map_or(0, |r| r.replay_depth), 0);
        set_value(w, entity, 6.0);
        assert_eq!(
            w.resource::<UndoStack>().undo_depth(),
            1,
            "no transaction is left open"
        );
    }

    #[test]
    fn dry_run_lists_steps_without_applying() {
        let root = regia_test_utils::unique_temp_dir("macro_dryrun");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        ok(w, "macro.record_start", json!({ "name": "dry" }));
        set_value(w, entity, 2.0);
        ok(w, "macro.record_stop", json!({}));

        // Undo to the start, then dry-run: nothing is applied.
        let mut stack = w.remove_resource::<UndoStack>().unwrap_or_default();
        while stack.undo(w) {}
        w.insert_resource(stack);
        assert_eq!(marker_value(w, entity), 1.0);
        let reply = ok(w, "macro.run", json!({ "name": "dry", "dry_run": true }));
        assert_eq!(reply["dry_run"], json!(true));
        assert_eq!(reply["steps"].as_array().map(Vec::len), Some(1));
        assert_eq!(marker_value(w, entity), 1.0, "a dry run applies nothing");
    }

    #[test]
    fn a_parameter_override_replaces_the_recorded_argument() {
        let root = regia_test_utils::unique_temp_dir("macro_override");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        ok(w, "macro.record_start", json!({ "name": "set" }));
        set_value(w, entity, 2.0);
        ok(
            w,
            "macro.record_stop",
            json!({ "parameters": [{ "name": "target", "step": 0, "arg": "value" }] }),
        );
        let mut stack = w.remove_resource::<UndoStack>().unwrap_or_default();
        while stack.undo(w) {}
        w.insert_resource(stack);

        ok(
            w,
            "macro.run",
            json!({ "name": "set", "parameters": { "target": 9.0 } }),
        );
        assert_eq!(marker_value(w, entity), 9.0);
    }

    #[test]
    fn list_reports_saved_macros() {
        let root = regia_test_utils::unique_temp_dir("macro_list");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        ok(w, "macro.record_start", json!({ "name": "alpha" }));
        set_value(w, entity, 2.0);
        ok(w, "macro.record_stop", json!({}));
        let reply = ok(w, "macro.list", json!({}));
        assert_eq!(reply["macros"], json!(["alpha"]));
    }

    #[test]
    fn a_bad_parameter_name_is_refused() {
        let root = regia_test_utils::unique_temp_dir("macro_badname");
        let mut app = app(&root);
        let w = app.world_mut();
        let err = call(w, "macro.record_start", json!({ "name": "../evil" })).unwrap_err();
        assert!(err.message.contains("name"));
        let err = call(w, "macro.run", json!({ "name": "../evil" })).unwrap_err();
        assert!(err.message.contains("name"));
        let err = call(w, "macro.run", json!({ "name": ".." })).unwrap_err();
        assert!(err.message.contains("name"));
    }

    /// Undoes every applied edit.
    fn undo_all(world: &mut World) {
        let mut stack = world.remove_resource::<UndoStack>().unwrap_or_default();
        while stack.undo(world) {}
        world.insert_resource(stack);
    }

    #[test]
    fn a_refused_stop_keeps_the_recording() {
        let root = regia_test_utils::unique_temp_dir("macro_keep");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        ok(w, "macro.record_start", json!({ "name": "keep" }));
        set_value(w, entity, 2.0);
        let err = call(
            w,
            "macro.record_stop",
            json!({ "parameters": [{ "name": "target", "step": 9, "arg": "value" }] }),
        )
        .unwrap_err();
        assert!(err.message.contains("step"));
        // The failed stop did not drop the first edit: another edit is still captured.
        set_value(w, entity, 4.0);
        let reply = ok(w, "macro.record_stop", json!({}));
        assert_eq!(reply["steps"], json!(2));
        undo_all(w);
        assert_eq!(marker_value(w, entity), 1.0);
        ok(w, "macro.run", json!({ "name": "keep" }));
        assert_eq!(marker_value(w, entity), 4.0);
        let mut stack = w.remove_resource::<UndoStack>().unwrap_or_default();
        assert!(stack.undo(w), "the two edits are one undo entry");
        assert!(!stack.undo(w));
        w.insert_resource(stack);
        assert_eq!(marker_value(w, entity), 1.0);
    }

    #[test]
    fn undo_navigation_is_not_a_step() {
        let root = regia_test_utils::unique_temp_dir("macro_noundo");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        ok(w, "macro.record_start", json!({ "name": "edits" }));
        set_value(w, entity, 2.0);
        ok(w, "editor.undo", json!({}));
        assert_eq!(marker_value(w, entity), 1.0);
        set_value(w, entity, 6.0);
        let reply = ok(w, "macro.record_stop", json!({}));
        assert_eq!(reply["steps"], json!(2));
        undo_all(w);
        ok(w, "macro.run", json!({ "name": "edits" }));
        assert_eq!(marker_value(w, entity), 6.0);
    }

    #[test]
    fn an_undo_between_steps_does_not_rebind_an_existing_entity() {
        let root = regia_test_utils::unique_temp_dir("macro_undo_window");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        ok(w, "macro.record_start", json!({ "name": "after_undo" }));
        let spawned = ok(w, "editor.spawn", json!({ "name": "Temp" }));
        let recorded = spawned["entity"].as_u64().unwrap();
        ok(w, "editor.undo", json!({}));
        assert!(named(w, "Temp").is_empty());
        set_value(w, entity, 4.0);
        ok(w, "macro.record_stop", json!({}));
        let mac = Macro::from_ron_str(
            &std::fs::read_to_string(root.join(MACRO_DIR).join("after_undo.macro.ron")).unwrap(),
        )
        .unwrap();
        assert_eq!(mac.steps.len(), 2);
        assert_eq!(
            mac.steps[1].args["entity"],
            json!(entity.to_bits()),
            "the pre-existing entity stays a literal id, not a bind to the undone spawn {recorded}"
        );
        undo_all(w);
        assert_eq!(marker_value(w, entity), 1.0);
        ok(w, "macro.run", json!({ "name": "after_undo" }));
        assert_eq!(marker_value(w, entity), 4.0);
        assert_eq!(named(w, "Temp").len(), 1, "the recorded spawn still replays");
    }

    #[test]
    fn a_spawn_then_edit_replays_onto_the_new_entity() {
        let root = regia_test_utils::unique_temp_dir("macro_bind");
        let mut app = app(&root);
        let w = app.world_mut();
        ok(w, "macro.record_start", json!({ "name": "bound" }));
        let spawned = ok(w, "editor.spawn", json!({ "name": "Bound" }));
        let recorded = spawned["entity"].as_u64().unwrap();
        ok(
            w,
            "editor.add_component",
            json!({ "entity": recorded, "component": "Marker", "value": { "value": 1.0 } }),
        );
        set_value(w, Entity::from_bits(recorded), 7.0);
        ok(w, "macro.record_stop", json!({}));
        let saved = std::fs::read_to_string(root.join(MACRO_DIR).join("bound.macro.ron")).unwrap();
        let mac = Macro::from_ron_str(&saved).unwrap();
        assert!(
            mac.steps[1].args["entity"].get("$bind").is_some(),
            "the component edit must bind to the spawned entity, not bits {recorded}: {}",
            mac.steps[1].args
        );
        assert!(mac.steps[2].args["entity"].get("$bind").is_some());
        assert_eq!(
            mac.steps[1].args["entity"]["$slot"],
            json!(0),
            "the spawned entity is the only user-visible id that step created"
        );

        undo_all(w);
        assert!(named(w, "Bound").is_empty());
        ok(w, "macro.run", json!({ "name": "bound" }));
        let created = named(w, "Bound");
        assert_eq!(created.len(), 1);
        assert_ne!(
            created[0].to_bits(),
            recorded,
            "replay must not require the recorded id"
        );
        assert_eq!(marker_value(w, created[0]), 7.0);

        // The whole spawn-and-edit is one undo entry, and a second run matches the first.
        let mut stack = w.remove_resource::<UndoStack>().unwrap_or_default();
        assert!(stack.undo(w));
        assert!(!stack.undo(w));
        w.insert_resource(stack);
        assert!(named(w, "Bound").is_empty());
        ok(w, "macro.run", json!({ "name": "bound" }));
        let again = named(w, "Bound");
        assert_eq!(again.len(), 1);
        assert_eq!(marker_value(w, again[0]), 7.0);
    }

    #[test]
    fn a_dangling_bind_rolls_the_replay_back() {
        let root = regia_test_utils::unique_temp_dir("macro_bind_miss");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 5.0);
        let mac = Macro {
            format_version: MACRO_FORMAT_VERSION,
            name: "dangling".into(),
            parameters: Vec::new(),
            steps: vec![
                MacroStep {
                    command: "editor.set_property".into(),
                    args: json!({
                        "entity": entity.to_bits(),
                        "component": "Marker",
                        "path": "value",
                        "value": 9.0
                    }),
                },
                MacroStep {
                    command: "editor.set_property".into(),
                    args: json!({
                        "entity": { "$bind": 0, "$slot": 0 },
                        "component": "Marker",
                        "path": "value",
                        "value": 3.0
                    }),
                },
            ],
        };
        let dir = root.join(MACRO_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("dangling.macro.ron"), mac.to_ron_string().unwrap()).unwrap();
        let err = call(w, "macro.run", json!({ "name": "dangling" })).unwrap_err();
        assert_eq!(
            err.data.as_ref().and_then(|d| d.get("reason")).cloned(),
            Some(json!("macro_bind_missing"))
        );
        assert_eq!(marker_value(w, entity), 5.0, "the first step rolled back");
    }

    #[test]
    fn an_out_of_range_override_does_not_panic() {
        let mac = Macro {
            format_version: MACRO_FORMAT_VERSION,
            name: "demo".into(),
            parameters: vec![MacroParameter {
                name: "height".into(),
                step: 4,
                arg: "translation".into(),
                default: json!(1),
            }],
            steps: vec![MacroStep {
                command: "editor.spawn".into(),
                args: json!({ "name": "A", "translation": [0.0, 1.0, 0.0] }),
            }],
        };
        let mut overrides = serde_json::Map::new();
        overrides.insert("height".into(), json!(2));
        assert!(mac.apply_overrides(&overrides).is_err());
    }

    /// The steps an open recording holds, and whether it is open.
    fn recording(world: &World) -> (bool, usize) {
        let recorder = world.resource::<MacroRecorder>();
        (recorder.active, recorder.steps.len())
    }

    /// Installs a save dialog that answers `answer`, a path under the folder it is given.
    fn answer_dialog(world: &mut World, answer: Option<&'static str>) {
        world.insert_resource(MacroSaveDialog(Arc::new(move |folder, suggested| {
            assert!(folder.is_dir(), "the dialog starts in a folder that exists");
            assert_eq!(suggested, "Macro.macro.ron");
            answer.map(|name| folder.join(name))
        })));
    }

    #[test]
    fn a_delete_command_is_told_from_the_others() {
        for method in ["editor.delete", "editor.delete_asset", "editor.folder_delete"] {
            assert!(is_delete(method, &json!({})), "{method}");
        }
        for method in [
            "editor.spawn",
            "editor.remove_component",
            "editor.undelete",
            "editor.deleted",
        ] {
            assert!(!is_delete(method, &json!({})), "{method}");
        }
        assert!(is_delete("editor.command", &json!({ "run": "outliner.delete" })));
        assert!(!is_delete(
            "editor.command",
            &json!({ "run": "outliner.duplicate" })
        ));
        assert!(is_delete("editor.menu_invoke", &json!({ "path": "Edit/Delete" })));
        assert!(!is_delete("editor.menu_invoke", &json!({ "path": "Edit/Copy" })));
    }

    #[test]
    fn the_delete_option_changes_during_a_recording_and_outlives_it() {
        let root = regia_test_utils::unique_temp_dir("macro_deletes");
        let mut app = app(&root);
        let w = app.world_mut();
        let doomed: Vec<Entity> = (0..3).map(|_| spawn_marker(w, 1.0)).collect();
        let delete = |w: &mut World, entity: Entity| {
            ok(w, "editor.delete", json!({ "entities": [entity.to_bits()] }));
            assert!(w.get_entity(entity).is_err(), "the command itself runs");
        };
        ok(w, "macro.record_start", json!({ "name": "tidy" }));
        delete(w, doomed[0]);
        assert_eq!(recording(w), (true, 1), "on by default");
        assert_eq!(toggle_record_deletes(w), "Macros leave Delete commands out");
        delete(w, doomed[1]);
        assert_eq!(recording(w), (true, 1));
        ok(w, "macro.record_stop", json!({ "save": false }));
        let state = ok(w, "macro.record_options", json!({}));
        assert_eq!(
            state,
            json!({ "recording": null, "steps": 0, "record_deletes": false })
        );
        let started = ok(w, "macro.record_start", json!({ "name": "again" }));
        assert_eq!(started["record_deletes"], json!(false));
        let state = ok(w, "macro.record_options", json!({ "record_deletes": true }));
        assert_eq!(state["recording"], json!("again"));
        delete(w, doomed[2]);
        assert_eq!(recording(w), (true, 1));
        assert!(call(w, "macro.record_options", json!({ "record_deletes": "yes" })).is_err());
    }

    #[test]
    fn stopping_from_the_palette_saves_the_file_the_dialog_names() {
        for (answer, name) in [
            ("grid-flip.macro.ron", "grid-flip"),
            ("short.ron", "short"),
            ("bare", "bare"),
        ] {
            let root = regia_test_utils::unique_temp_dir("macro_dialog");
            let mut app = app(&root);
            let w = app.world_mut();
            let entity = spawn_marker(w, 1.0);
            answer_dialog(w, Some(answer));
            toggle_record(w);
            set_value(w, entity, 2.0);
            assert_eq!(toggle_record(w), format!("Saved macro {name}"));
            assert_eq!(recording(w), (false, 0));
            assert_eq!(ok(w, "macro.list", json!({}))["macros"], json!([name]));
        }
    }

    #[test]
    fn a_dialog_that_gives_no_usable_file_keeps_the_recording() {
        let root = regia_test_utils::unique_temp_dir("macro_dialog_keep");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        std::fs::create_dir_all(root.join(MACRO_DIR)).unwrap();
        std::fs::write(root.join(MACRO_DIR).join("taken.macro.ron"), "kept").unwrap();
        toggle_record(w);
        set_value(w, entity, 2.0);
        for answer in [
            None,
            Some("not a name.macro.ron"),
            Some("../outside.macro.ron"),
            // The dialog did not ask about replacing `taken.macro.ron`.
            Some("taken"),
        ] {
            answer_dialog(w, answer);
            let status = toggle_record(w);
            assert!(status.contains("still recording"), "{answer:?}: {status}");
            assert_eq!(recording(w), (true, 1), "{answer:?}");
        }
        assert!(!root.join("outside.macro.ron").exists());
        let kept = std::fs::read_to_string(root.join(MACRO_DIR).join("taken.macro.ron")).unwrap();
        assert_eq!(kept, "kept");
        assert_eq!(discard_recording(w), "Macro recording discarded (1 steps)");
        assert_eq!(recording(w), (false, 0));
        assert_eq!(discard_recording(w), "No macro recording to discard");
    }

    #[test]
    fn an_agent_stop_from_the_palette_command_never_opens_the_dialog() {
        let root = regia_test_utils::unique_temp_dir("macro_dialog_agent");
        let mut app = app(&root);
        let w = app.world_mut();
        let entity = spawn_marker(w, 1.0);
        w.insert_resource(MacroSaveDialog(Arc::new(|_, _| {
            panic!("an agent call must not wait for a dialog")
        })));
        ok(w, "editor.command", json!({ "run": "macro.toggle_record" }));
        set_value(w, entity, 2.0);
        ok(w, "editor.command", json!({ "run": "macro.toggle_record" }));
        assert_eq!(ok(w, "macro.list", json!({}))["macros"], json!(["Macro"]));
        let saved = Macro::from_ron_str(
            &std::fs::read_to_string(root.join(MACRO_DIR).join("Macro.macro.ron")).unwrap(),
        )
        .unwrap();
        let commands: Vec<&str> = saved.steps.iter().map(|step| step.command.as_str()).collect();
        assert_eq!(
            commands,
            ["editor.set_property"],
            "stopping the recording is not one of its steps"
        );
    }

    /// Entities whose name component equals `name`.
    fn named(world: &World, name: &str) -> Vec<Entity> {
        world
            .iter_entities()
            .filter(|entity| {
                entity
                    .get::<regia_scene::components::Name>()
                    .is_some_and(|found| found.as_str() == name)
            })
            .map(|entity| entity.id())
            .collect()
    }
}
