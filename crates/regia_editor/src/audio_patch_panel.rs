// SPDX-License-Identifier: MPL-2.0
//! Audio Patch inspector and patch-file edits (ADR-10464, ADR-15103).
//!
//! Opening a `.audiopatch.ron` file shows its layers, its parameter bindings and the version
//! stored in the file. Open reads the RON without calling `AudioPatchDef::from_ron`,
//! `migrate_to_latest` or `to_ron`, and it does not write the file. A newer file is displayed
//! as stored. A version this engine's loader would migrate stays at the version the file names.
//!
//! Opening focuses the DSP Graph dock. [`audio_patch_panel`] still draws the inspector lines.
//! `editor.audio_patch_edit` writes through the current serializer after an explicit upgrade
//! when the stored version is older. Each write is one entry on the editor undo stack.
//! Live edits of a playing patch stay on `editor.set_property` for the entity that carries
//! `AudioPatchSource`.

use std::{io::Read as _, path::Path};

use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_audio::{
    AudioPatchDef, PATCH_VERSION, PatchGranularDef, PatchKeyDef, PatchOneShotDef, PatchTriggerDef,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::{CommandTouch, EditorCommand, UndoStack};
use crate::viewport_agent::Handler;

/// The most bytes the inspector reads from one patch file.
pub const AUDIO_PATCH_READ_LIMIT: u64 = 8 * 1024 * 1024;

const HINT: &str = "see book/agents/audio-patch-panel.md";

/// A failed open: a stable lowercase code and a message.
#[derive(Clone, Debug, PartialEq, Eq)]
struct InspectError {
    code: String,
    message: String,
}

impl InspectError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    /// `data.reason` is the stable code. `data.code` stays `F0002` or `F0003`.
    fn rpc(&self) -> RpcError {
        let (num, regia) = if self.code.ends_with("_not_found") {
            (protocol::NOT_FOUND, "F0003")
        } else {
            (protocol::INVALID_PARAMS, "F0002")
        };
        let mut err = RpcError::new(num, regia, self.message.clone(), HINT);
        if let Some(Value::Object(data)) = err.data.as_mut() {
            data.insert("reason".into(), Value::String(self.code.clone()));
        }
        err
    }
}

/// One parameter the inspector shows.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPatchParamView {
    /// Parameter name.
    pub name: String,
    /// Declared minimum.
    pub min: f32,
    /// Declared maximum.
    pub max: f32,
    /// Reflected field that drives the parameter, when the file sets one.
    pub binding: Option<AudioPatchBindingView>,
}

/// A reflected-field binding (`component.field`, then `value * scale + offset`).
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPatchBindingView {
    /// Parameter this binding drives.
    pub parameter: String,
    /// Short type name of the component.
    pub component: String,
    /// Reflect path of the field.
    pub field: String,
    /// Multiplier applied to the field value.
    pub scale: f32,
    /// Offset added after the multiplier.
    pub offset: f32,
}

/// One key of a crossfaded loop set.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPatchKeyView {
    /// Parameter value this key sits at.
    pub value: f32,
    /// Path of the loop sound.
    pub sound: String,
}

/// A one-shot layer as the file stores it.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPatchOneShotView {
    /// Sound paths, in round-robin order.
    pub sounds: Vec<String>,
    /// `rising`, `falling`, `every` or `manual`.
    pub trigger: String,
    /// Watched parameter, when the trigger has one.
    pub parameter: Option<String>,
    /// Threshold or step, when the trigger has one.
    pub level: Option<f32>,
    /// Minimum seconds between two shots.
    pub cooldown_secs: f32,
}

/// A granular layer as the file stores it.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPatchGranularView {
    /// Path of the source sound.
    pub sound: String,
    /// Grain length in seconds.
    pub grain_secs: f32,
    /// Grains started per second.
    pub density_hz: f32,
    /// Where grains start, `0..1` of the source length.
    pub position: f32,
}

/// One layer. `kind` is `None` when the layer names none of its sources, or more than one.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPatchLayerView {
    /// Layer name.
    pub name: String,
    /// `loop`, `keys`, `one_shot` or `granular`.
    pub kind: Option<String>,
    /// Why `kind` is `None`.
    pub problem: Option<String>,
    /// Loop sound, when the layer sets one.
    pub sound: Option<String>,
    /// Crossfaded loop keys.
    pub keys: Vec<AudioPatchKeyView>,
    /// One-shot source, when the layer sets one.
    pub one_shot: Option<AudioPatchOneShotView>,
    /// Granular source, when the layer sets one.
    pub granular: Option<AudioPatchGranularView>,
}

/// The read-only view of one `.audiopatch.ron` file.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioPatchView {
    /// Project-relative path (`assets/…`).
    pub path: String,
    /// The `version` field as stored. Not rewritten.
    pub version: u32,
    /// `regia_audio::PATCH_VERSION` at the time of the read. Informational: the file is not updated to it.
    pub engine_version: u32,
    /// Patch name. Empty when the body could not be read.
    pub name: String,
    /// Bus name, when the file sets one.
    pub bus: Option<String>,
    /// Parameters, in file order.
    pub parameters: Vec<AudioPatchParamView>,
    /// Layers, in file order.
    pub layers: Vec<AudioPatchLayerView>,
    /// Bindings taken from the parameters that set one.
    pub bindings: Vec<AudioPatchBindingView>,
    /// Set when the version could be read and the body could not.
    pub body_error: Option<String>,
}

/// The inspector's edit-world state. `None` view means nothing is open.
#[derive(Resource, Default)]
pub struct AudioPatchPanel {
    view: Option<AudioPatchView>,
    error: Option<InspectError>,
    canvas: Option<crate::dsp::canvas::CanvasGraph>,
    /// Decoded body when the stored version is one this editor can edit.
    source: Option<AudioPatchDef>,
    /// Exact file bytes last loaded or written.
    saved: Vec<u8>,
    /// True when memory holds an edit that has not been written.
    dirty: bool,
    reload: crate::dsp::reload::ReloadPrompt,
    /// Disk bytes captured when a conflict was raised.
    last_disk: Vec<u8>,
    /// Disk bytes the user chose to keep the editor copy over: the next edit may replace them.
    kept_disk: Option<Vec<u8>>,
}

impl AudioPatchPanel {
    /// The open view, when a file was read.
    pub fn view(&self) -> Option<&AudioPatchView> {
        self.view.as_ref()
    }

    /// The graph projected from the supported patch body during open.
    pub(crate) fn canvas(&self) -> Option<&crate::dsp::canvas::CanvasGraph> {
        self.canvas.as_ref()
    }
}

/// Reads `text` as a patch and returns the view. Does not migrate and does not write.
///
/// A body this engine's struct cannot deserialize still returns the peeked version and
/// `body_error`. A text with no version is `audio_patch_parse`.
///
/// # Errors
/// `audio_patch_parse` when the text has no readable version. The open method maps this
/// string into that agent code.
pub fn inspect_ron(path: &str, text: &str) -> Result<AudioPatchView, String> {
    inspect_body(path, text).map(|(view, _)| view)
}

fn inspect_body(path: &str, text: &str) -> Result<(AudioPatchView, Option<AudioPatchDef>), String> {
    let peeked = regia_core::version::peek_ron_version(text)
        .map_err(|err| format!("cannot read the patch version: {err}"))?;
    match ron::from_str::<AudioPatchDef>(text) {
        Ok(def) => Ok((
            view_from_def(path, &def),
            (1..=PATCH_VERSION).contains(&peeked).then_some(def),
        )),
        Err(err) => Ok((
            AudioPatchView {
                path: path.to_owned(),
                version: peeked,
                engine_version: PATCH_VERSION,
                name: String::new(),
                bus: None,
                parameters: Vec::new(),
                layers: Vec::new(),
                bindings: Vec::new(),
                body_error: Some(err.to_string()),
            },
            None,
        )),
    }
}

fn view_from_def(path: &str, def: &AudioPatchDef) -> AudioPatchView {
    let mut bindings = Vec::new();
    let parameters = def
        .parameters
        .iter()
        .map(|param| {
            let binding = param.binding.as_ref().map(|bound| {
                let view = AudioPatchBindingView {
                    parameter: param.name.clone(),
                    component: bound.component.clone(),
                    field: bound.field.clone(),
                    scale: bound.scale,
                    offset: bound.offset,
                };
                bindings.push(view.clone());
                view
            });
            AudioPatchParamView {
                name: param.name.clone(),
                min: param.min,
                max: param.max,
                binding,
            }
        })
        .collect();
    let layers = def.layers.iter().map(layer_view).collect();
    AudioPatchView {
        path: path.to_owned(),
        version: def.version,
        engine_version: PATCH_VERSION,
        name: def.name.clone(),
        bus: def.bus.clone(),
        parameters,
        layers,
        bindings,
        body_error: None,
    }
}

fn layer_view(layer: &regia_audio::PatchLayerDef) -> AudioPatchLayerView {
    let (kind, problem) = match layer.kind() {
        Ok(kind) => (Some(kind.as_str().to_owned()), None),
        Err(err) => (None, Some(err.to_string())),
    };
    AudioPatchLayerView {
        name: layer.name.clone(),
        kind,
        problem,
        sound: layer.sound.clone(),
        keys: layer.keys.iter().map(key_view).collect(),
        one_shot: layer.one_shot.as_ref().map(one_shot_view),
        granular: layer.granular.as_ref().map(granular_view),
    }
}

fn key_view(key: &PatchKeyDef) -> AudioPatchKeyView {
    AudioPatchKeyView {
        value: key.value,
        sound: key.sound.clone(),
    }
}

fn one_shot_view(shot: &PatchOneShotDef) -> AudioPatchOneShotView {
    let (trigger, parameter, level) = match &shot.trigger {
        PatchTriggerDef::Rising { parameter, threshold } => {
            ("rising".to_owned(), Some(parameter.clone()), Some(*threshold))
        }
        PatchTriggerDef::Falling { parameter, threshold } => {
            ("falling".to_owned(), Some(parameter.clone()), Some(*threshold))
        }
        PatchTriggerDef::Every { parameter, step } => {
            ("every".to_owned(), Some(parameter.clone()), Some(*step))
        }
        PatchTriggerDef::Manual => ("manual".to_owned(), None, None),
    };
    AudioPatchOneShotView {
        sounds: shot.sounds.clone(),
        trigger,
        parameter,
        level,
        cooldown_secs: shot.cooldown_secs,
    }
}

fn granular_view(grain: &PatchGranularDef) -> AudioPatchGranularView {
    AudioPatchGranularView {
        sound: grain.sound.clone(),
        grain_secs: grain.grain_secs,
        density_hz: grain.density_hz,
        position: grain.position,
    }
}

/// Lines the panel draws for `view`. Labels only: the inspector does not edit.
#[must_use]
pub fn inspector_lines(view: &AudioPatchView) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!("Audio Patch  {}", view.path));
    lines.push(format!(
        "version {}  (engine reads {})  read-only",
        view.version, view.engine_version
    ));
    if view.version != view.engine_version {
        lines.push("This file was not migrated and was not written.".to_owned());
    } else {
        lines.push("This file was not written.".to_owned());
    }
    lines.push(format!("name: {}", view.name));
    lines.push(format!("bus: {}", view.bus.as_deref().unwrap_or("")));
    lines.push("parameters:".to_owned());
    for param in &view.parameters {
        let bound = param.binding.as_ref().map_or_else(
            || "no binding".to_owned(),
            |binding| {
                format!(
                    "{} . {}  scale {}  offset {}",
                    binding.component, binding.field, binding.scale, binding.offset
                )
            },
        );
        lines.push(format!("  {}  {}..{}  {bound}", param.name, param.min, param.max));
    }
    lines.push("bindings:".to_owned());
    for binding in &view.bindings {
        lines.push(format!(
            "  {}  {} . {}  scale {}  offset {}",
            binding.parameter, binding.component, binding.field, binding.scale, binding.offset
        ));
    }
    lines.push("layers:".to_owned());
    for layer in &view.layers {
        let kind = layer.kind.as_deref().unwrap_or("unresolved");
        let problem = layer
            .problem
            .as_deref()
            .map(|text| format!("  {text}"))
            .unwrap_or_default();
        lines.push(format!("  {}  {kind}{problem}", layer.name));
        if let Some(sound) = &layer.sound {
            lines.push(format!("    sound {sound}"));
        }
        for key in &layer.keys {
            lines.push(format!("    key {}  {}", key.value, key.sound));
        }
        if let Some(shot) = &layer.one_shot {
            lines.push(format!(
                "    one-shot {}  {}",
                shot.trigger,
                shot.sounds.join(", ")
            ));
        }
        if let Some(grain) = &layer.granular {
            lines.push(format!("    granular {}", grain.sound));
        }
    }
    if let Some(err) = &view.body_error {
        lines.push(format!("body: {err}"));
    }
    lines
}

/// Draws the open patch, or a line that nothing is open. Does not write a file.
pub fn audio_patch_panel(ui: &mut egui::Ui, world: &World) {
    ui.heading(tr!("ed-audio-patch-panel-audio-patch", "Audio Patch"));
    let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
        ui.label(tr!(
            "ed-audio-patch-panel-no-audio-patch-is-open",
            "No audio patch is open."
        ));
        return;
    };
    if let Some(err) = &panel.error {
        ui.label(crate::data_panels::sentence(&err.message));
    }
    if let Some(view) = &panel.view {
        for line in inspector_lines(view) {
            ui.label(line);
        }
    } else if panel.error.is_none() {
        ui.label(tr!(
            "ed-audio-patch-panel-no-audio-patch-is-open",
            "No audio patch is open."
        ));
    }
}

fn finite(value: f32) -> Value {
    serde_json::Number::from_f64(f64::from(value)).map_or(Value::Null, Value::Number)
}

fn view_json(view: &AudioPatchView) -> Value {
    json!({
        "open": true,
        "path": view.path,
        "read_only": true,
        "wrote": false,
        "migrated": false,
        "version": view.version,
        "engine_version": view.engine_version,
        "name": view.name,
        "bus": view.bus,
        "parameters": view.parameters.iter().map(param_json).collect::<Vec<_>>(),
        "layers": view.layers.iter().map(layer_json).collect::<Vec<_>>(),
        "bindings": view.bindings.iter().map(binding_json).collect::<Vec<_>>(),
        "body_error": view.body_error,
    })
}

fn binding_json(binding: &AudioPatchBindingView) -> Value {
    json!({
        "parameter": binding.parameter,
        "component": binding.component,
        "field": binding.field,
        "scale": finite(binding.scale),
        "offset": finite(binding.offset),
    })
}

fn param_json(param: &AudioPatchParamView) -> Value {
    json!({
        "name": param.name,
        "min": finite(param.min),
        "max": finite(param.max),
        "binding": param.binding.as_ref().map(|binding| json!({
            "component": binding.component,
            "field": binding.field,
            "scale": finite(binding.scale),
            "offset": finite(binding.offset),
        })),
    })
}

fn layer_json(layer: &AudioPatchLayerView) -> Value {
    json!({
        "name": layer.name,
        "kind": layer.kind,
        "problem": layer.problem,
        "sound": layer.sound,
        "keys": layer.keys.iter().map(|key| json!({
            "value": finite(key.value),
            "sound": key.sound,
        })).collect::<Vec<_>>(),
        "one_shot": layer.one_shot.as_ref().map(|shot| json!({
            "sounds": shot.sounds,
            "trigger": shot.trigger,
            "parameter": shot.parameter,
            "level": shot.level.map(finite),
            "cooldown_secs": finite(shot.cooldown_secs),
        })),
        "granular": layer.granular.as_ref().map(|grain| json!({
            "sound": grain.sound,
            "grain_secs": finite(grain.grain_secs),
            "density_hz": finite(grain.density_hz),
            "position": finite(grain.position),
        })),
    })
}

fn state_json(panel: &AudioPatchPanel) -> Value {
    if let Some(view) = &panel.view {
        return view_json(view);
    }
    match &panel.error {
        Some(err) => json!({
            "open": false,
            "error": { "code": err.code, "message": err.message },
        }),
        None => json!({ "open": false }),
    }
}

fn install_loaded(world: &mut World, view: AudioPatchView, def: Option<AudioPatchDef>, text: &str) -> Value {
    let json = view_json(&view);
    let canvas = def.as_ref().map(crate::dsp::canvas::patch_graph);
    world.insert_resource(AudioPatchPanel {
        view: Some(view),
        error: None,
        canvas,
        source: def,
        saved: text.as_bytes().to_vec(),
        dirty: false,
        reload: crate::dsp::reload::ReloadPrompt::default(),
        last_disk: Vec::new(),
        kept_disk: None,
    });
    json
}

fn store_error(world: &mut World, err: InspectError) -> RpcError {
    let rpc = err.rpc();
    world.insert_resource(AudioPatchPanel {
        view: None,
        error: Some(err),
        ..AudioPatchPanel::default()
    });
    rpc
}

fn clear_with_rpc(world: &mut World, err: RpcError) -> RpcError {
    let code = err
        .data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("audio_patch_bad_path");
    world.insert_resource(AudioPatchPanel {
        view: None,
        error: Some(InspectError::new(code, err.message.clone())),
        ..AudioPatchPanel::default()
    });
    err
}

fn patch_path(raw: &str) -> Result<String, InspectError> {
    if raw.is_empty() || raw.contains('\0') || Path::new(raw).is_absolute() {
        return Err(InspectError::new(
            "audio_patch_bad_path",
            "path must be a project-relative .audiopatch.ron path",
        ));
    }
    let rel = crate::asset_open::project_relative(raw);
    if !rel.to_ascii_lowercase().ends_with(".audiopatch.ron") {
        return Err(InspectError::new(
            "audio_patch_bad_path",
            "path must end with .audiopatch.ron",
        ));
    }
    Ok(rel)
}

fn read_patch(full: &Path) -> Result<String, InspectError> {
    let meta = match std::fs::metadata(full) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(InspectError::new(
                "audio_patch_not_found",
                format!("no file {}", full.display()),
            ));
        }
        Err(err) => {
            return Err(InspectError::new(
                "audio_patch_unreadable",
                format!("cannot read {}: {err}", full.display()),
            ));
        }
    };
    if !meta.is_file() {
        return Err(InspectError::new(
            "audio_patch_bad_path",
            format!("{} is not a file", full.display()),
        ));
    }
    if meta.len() > AUDIO_PATCH_READ_LIMIT {
        return Err(InspectError::new(
            "audio_patch_too_large",
            format!(
                "{} is {} bytes; the inspector reads at most {AUDIO_PATCH_READ_LIMIT}",
                full.display(),
                meta.len()
            ),
        ));
    }
    let mut bytes = Vec::new();
    regia_agent::confined_fs::open(full)
        .and_then(|file| file.take(AUDIO_PATCH_READ_LIMIT + 1).read_to_end(&mut bytes))
        .map_err(|err| {
            InspectError::new(
                "audio_patch_unreadable",
                format!("cannot read {}: {err}", full.display()),
            )
        })?;
    if bytes.len() as u64 > AUDIO_PATCH_READ_LIMIT {
        return Err(InspectError::new(
            "audio_patch_too_large",
            format!("{} exceeds {AUDIO_PATCH_READ_LIMIT} bytes", full.display()),
        ));
    }
    String::from_utf8(bytes).map_err(|_| {
        InspectError::new(
            "audio_patch_unreadable",
            format!("{} is not UTF-8", full.display()),
        )
    })
}

fn audio_patch_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!(target: "regia_editor", "audio_patch_open").entered();
    let root = match crate::agent_ext::project_root(world) {
        Ok(root) => root,
        Err(_) => {
            return Err(store_error(
                world,
                InspectError::new("audio_patch_no_project", "no project is open"),
            ));
        }
    };
    let raw = match params.get("path") {
        Some(Value::String(path)) => path.as_str(),
        Some(_) => {
            return Err(store_error(
                world,
                InspectError::new("audio_patch_bad_path", "path must be a string"),
            ));
        }
        None => {
            return Err(store_error(
                world,
                InspectError::new("audio_patch_bad_path", "path is required"),
            ));
        }
    };
    let rel = patch_path(raw).map_err(|err| store_error(world, err))?;
    let full = regia_agent::req_path::project_path_in(&root, "path", &rel)
        .map_err(|err| clear_with_rpc(world, err))?;
    let text = read_patch(&full).map_err(|err| store_error(world, err))?;
    let (view, def) = inspect_body(&rel, &text)
        .map_err(|message| store_error(world, InspectError::new("audio_patch_parse", message)))?;
    Ok(install_loaded(world, view, def, &text))
}

fn audio_patch_state(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let panel = world.get_resource::<AudioPatchPanel>();
    Ok(match panel {
        Some(panel) => state_json(panel),
        None => json!({ "open": false }),
    })
}

fn edit_code(code: &str, message: impl Into<String>) -> InspectError {
    InspectError::new(code, message)
}

struct ParamEdit {
    index: i64,
    min: Option<f64>,
    max: Option<f64>,
    smoothing_secs: Option<f64>,
}

struct LayerEdit {
    index: i64,
    volume_db: Option<f64>,
    name: Option<String>,
}

enum PatchEdit {
    Param(ParamEdit),
    Layer(LayerEdit),
}

fn opt_f64(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Option<f64>, InspectError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .map(Some)
            .ok_or_else(|| edit_code("audio_patch_bad_op", format!("{key} must be a number"))),
        Some(_) => Err(edit_code("audio_patch_bad_op", format!("{key} must be a number"))),
    }
}

fn index_field(obj: &serde_json::Map<String, Value>) -> Result<i64, InspectError> {
    match obj.get("index") {
        Some(Value::Number(number)) => number
            .as_i64()
            .ok_or_else(|| edit_code("audio_patch_bad_op", "index must be an integer")),
        _ => Err(edit_code("audio_patch_bad_op", "index must be an integer")),
    }
}

fn parse_param(obj: &serde_json::Map<String, Value>) -> Result<ParamEdit, InspectError> {
    let edit = ParamEdit {
        index: index_field(obj)?,
        min: opt_f64(obj, "min")?,
        max: opt_f64(obj, "max")?,
        smoothing_secs: opt_f64(obj, "smoothing_secs")?,
    };
    if edit.min.is_none() && edit.max.is_none() && edit.smoothing_secs.is_none() {
        return Err(edit_code(
            "audio_patch_bad_op",
            "set_parameter needs min, max or smoothing_secs",
        ));
    }
    Ok(edit)
}

fn parse_layer(obj: &serde_json::Map<String, Value>) -> Result<LayerEdit, InspectError> {
    let name = match obj.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(name.clone()),
        Some(_) => return Err(edit_code("audio_patch_bad_op", "name must be a string")),
    };
    let edit = LayerEdit {
        index: index_field(obj)?,
        volume_db: opt_f64(obj, "volume_db")?,
        name,
    };
    if edit.volume_db.is_none() && edit.name.is_none() {
        return Err(edit_code(
            "audio_patch_bad_op",
            "set_layer needs volume_db or name",
        ));
    }
    Ok(edit)
}

fn parse_edit(params: &Value) -> Result<(bool, Vec<PatchEdit>), InspectError> {
    let upgrade = match params.get("upgrade") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(edit_code("audio_patch_bad_op", "upgrade must be a boolean")),
    };
    let ops = match params.get("ops") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(ops)) => ops.clone(),
        Some(_) => return Err(edit_code("audio_patch_bad_op", "ops must be an array")),
    };
    if ops.len() > 32 {
        return Err(edit_code("audio_patch_bad_op", "ops holds at most 32 edits"));
    }
    let mut parsed = Vec::with_capacity(ops.len());
    for op in ops {
        let Some(obj) = op.as_object() else {
            return Err(edit_code("audio_patch_bad_op", "each op must be an object"));
        };
        let Some(name) = obj.get("op").and_then(Value::as_str) else {
            return Err(edit_code("audio_patch_bad_op", "op is required"));
        };
        match name {
            "set_parameter" => parsed.push(PatchEdit::Param(parse_param(obj)?)),
            "set_layer" => parsed.push(PatchEdit::Layer(parse_layer(obj)?)),
            _ => return Err(edit_code("audio_patch_bad_op", "unknown op")),
        }
    }
    Ok((upgrade, parsed))
}

fn finite_f32(value: f64) -> Result<f32, InspectError> {
    let number = value as f32;
    if number.is_finite() {
        Ok(number)
    } else {
        Err(edit_code("audio_patch_bad_value", "a number must be finite"))
    }
}

fn range_index(index: i64, len: usize) -> Result<usize, InspectError> {
    let Ok(index) = usize::try_from(index) else {
        return Err(edit_code("audio_patch_bad_index", "index is out of range"));
    };
    if index >= len {
        return Err(edit_code("audio_patch_bad_index", "index is out of range"));
    }
    Ok(index)
}

fn apply_patch_ops(def: &mut AudioPatchDef, ops: &[PatchEdit]) -> Result<(), InspectError> {
    for op in ops {
        match op {
            PatchEdit::Param(edit) => {
                let index = range_index(edit.index, def.parameters.len())?;
                let param = &mut def.parameters[index];
                if let Some(min) = edit.min {
                    param.min = finite_f32(min)?;
                }
                if let Some(max) = edit.max {
                    param.max = finite_f32(max)?;
                }
                if let Some(smoothing) = edit.smoothing_secs {
                    param.smoothing_secs = finite_f32(smoothing)?;
                }
            }
            PatchEdit::Layer(edit) => {
                let index = range_index(edit.index, def.layers.len())?;
                let layer = &mut def.layers[index];
                if let Some(volume) = edit.volume_db {
                    layer.volume_db = finite_f32(volume)?;
                }
                if let Some(name) = &edit.name {
                    if name.is_empty() {
                        return Err(edit_code(
                            "audio_patch_bad_value",
                            "a layer name must not be empty",
                        ));
                    }
                    layer.name.clone_from(name);
                }
            }
        }
    }
    Ok(())
}

fn coalesce_key(upgrade: bool, ops: &[PatchEdit]) -> Option<String> {
    match (upgrade, ops) {
        (true, []) => Some("upgrade".to_owned()),
        (false, [PatchEdit::Param(edit)]) => Some(format!("param:{}", edit.index)),
        (false, [PatchEdit::Layer(edit)]) => Some(format!("layer:{}", edit.index)),
        _ => None,
    }
}

fn patch_file(world: &World, rel: &str) -> Result<std::path::PathBuf, String> {
    let root = crate::agent_ext::project_root(world).map_err(|err| err.message.clone())?;
    regia_agent::req_path::project_path_in(&root, "path", rel).map_err(|err| err.message.clone())
}

/// Writes the patch at `rel` when its file still holds one of `expected` (or is gone, so there is
/// nothing to lose) and returns the bytes it replaced. A file that holds anything else changed on
/// disk since the editor read or wrote it: nothing is written, and when that patch is open the
/// conflict prompt is raised with the disk copy.
fn write_patch_over(
    world: &mut World,
    rel: &str,
    expected: &[&[u8]],
    bytes: &[u8],
) -> Result<Vec<u8>, String> {
    let full = patch_file(world, rel)?;
    let disk = match std::fs::read(&full) {
        Ok(disk) => Some(disk),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(format!("cannot read {}: {err}", full.display())),
    };
    if let Some(disk) = &disk
        && !expected.contains(&disk.as_slice())
    {
        raise_patch_conflict(world, rel, disk);
        return Err(format!(
            "{rel} changed on disk since it was opened or saved; nothing was written (open it again for the \
             disk copy, or choose Keep mine in the DSP Graph panel, then try again)"
        ));
    }
    crate::atomic_write::write_atomic(&full, bytes)?;
    Ok(disk.unwrap_or_else(|| expected.first().map(|b| b.to_vec()).unwrap_or_default()))
}

/// Asks the user to choose between the editor copy and `disk` when the patch at `rel` is open.
fn raise_patch_conflict(world: &mut World, rel: &str, disk: &[u8]) {
    if let Some(mut panel) = world.get_resource_mut::<AudioPatchPanel>()
        && panel.view.as_ref().is_some_and(|view| view.path == rel)
    {
        panel.reload.observe(crate::dsp::reload::ReloadClass::Conflict);
        panel.last_disk = disk.to_vec();
        panel.kept_disk = None;
    }
}

fn reload_saved(world: &mut World, path: &str, text: &str) {
    match inspect_body(path, text) {
        Ok((view, def)) => {
            let _ = install_loaded(world, view, def, text);
        }
        Err(message) => tracing::warn!("audio patch reload failed: {message}"),
    }
}

struct AudioPatchFileEdit {
    path: String,
    before: Vec<u8>,
    after: Vec<u8>,
    key: Option<String>,
}

impl AudioPatchFileEdit {
    /// Replaces `expected`, the bytes this step left on disk, with `bytes`.
    fn write_reload(&self, world: &mut World, expected: &[u8], bytes: &[u8]) {
        if let Err(message) = write_patch_over(world, &self.path, &[expected, bytes], bytes) {
            tracing::warn!("audio patch undo write failed: {message}");
            return;
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            tracing::warn!("audio patch undo bytes are not UTF-8");
            return;
        };
        reload_saved(world, &self.path, text);
    }
}

impl EditorCommand for AudioPatchFileEdit {
    fn apply(&mut self, world: &mut World) {
        self.write_reload(world, &self.before, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        self.write_reload(world, &self.after, &self.before);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = (next as &dyn std::any::Any).downcast_ref::<AudioPatchFileEdit>() else {
            return false;
        };
        if self.path == next.path && self.key.is_some() && self.key == next.key && self.after == next.before {
            self.after.clone_from(&next.after);
            true
        } else {
            false
        }
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::asset(self.path.clone(), self.key.clone())]
    }

    fn description(&self) -> String {
        let path = &self.path;
        format!("Audio patch: {path}")
    }
}

/// Applies `upgrade` and `ops` to the open patch. Shape errors are reported before the open check.
/// A write is one global undo entry. The open view stays unread and unmigrated.
pub(crate) fn edit_open_patch(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (upgrade, ops) = parse_edit(params).map_err(|err| err.rpc())?;
    let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
        return Err(edit_code("audio_patch_not_open", "no audio patch is open").rpc());
    };
    if panel.view.is_none() {
        return Err(edit_code("audio_patch_not_open", "no audio patch is open").rpc());
    }
    let Some(source) = panel.source.clone() else {
        return Err(edit_code("audio_patch_not_editable", "the open patch cannot be edited").rpc());
    };
    let path = panel
        .view
        .as_ref()
        .map(|view| view.path.clone())
        .unwrap_or_default();
    let saved = panel.saved.clone();
    let kept = panel.kept_disk.clone();
    if source.version < PATCH_VERSION && !upgrade {
        return Err(edit_code(
            "audio_patch_needs_upgrade",
            "pass upgrade true to write the current patch serializer",
        )
        .rpc());
    }
    let mut next = source.clone();
    if upgrade {
        next.migrate_to_latest()
            .map_err(|err| edit_code("audio_patch_not_editable", err.to_string()).rpc())?;
    }
    apply_patch_ops(&mut next, &ops).map_err(|err| err.rpc())?;
    if next == source {
        return Err(edit_code("audio_patch_unchanged", "the patch is unchanged").rpc());
    }
    let text = next
        .to_ron()
        .map_err(|err| edit_code("audio_patch_io_failed", err.to_string()).rpc())?;
    let expected: Vec<&[u8]> = std::iter::once(saved.as_slice()).chain(kept.as_deref()).collect();
    let replaced = write_patch_over(world, &path, &expected, text.as_bytes())
        .map_err(|message| edit_code("audio_patch_io_failed", message).rpc())?;
    reload_saved(world, &path, &text);
    let command = AudioPatchFileEdit {
        path,
        before: replaced,
        after: text.into_bytes(),
        key: coalesce_key(upgrade, &ops),
    };
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(command));
    let depth = world.resource::<UndoStack>().undo_depth();
    Ok(json!({ "wrote": true, "version": next.version, "undo_depth": depth }))
}

fn audio_patch_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_open_patch(world, params)
}

/// Whether the open patch is waiting on a disk conflict.
#[must_use]
pub(crate) fn patch_conflict(world: &World) -> bool {
    world
        .get_resource::<AudioPatchPanel>()
        .is_some_and(|panel| panel.reload.conflict())
}

/// Clears a patch conflict and keeps the editor copy. Does not write: the next edit may replace
/// the disk copy the prompt was about, and no other.
pub(crate) fn keep_patch_mine(world: &mut World) {
    if let Some(mut panel) = world.get_resource_mut::<AudioPatchPanel>()
        && panel.reload.conflict()
    {
        panel.reload.keep_mine();
        panel.kept_disk = Some(panel.last_disk.clone());
    }
}

/// Compares `disk` with the open patch. A clean change replaces memory. An unsaved edit raises
/// the conflict prompt. A body that does not decode leaves the open patch as it is.
pub(crate) fn note_patch_disk(world: &mut World, disk: &[u8]) {
    let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
        return;
    };
    let Some(view) = panel.view.as_ref() else {
        return;
    };
    let path = view.path.clone();
    let dirty = panel.dirty;
    let changed = disk != panel.saved.as_slice();
    match crate::dsp::reload::classify(dirty, changed) {
        crate::dsp::reload::ReloadClass::Unchanged => {}
        crate::dsp::reload::ReloadClass::Silent => {
            let Ok(text) = std::str::from_utf8(disk) else {
                return;
            };
            let Ok((view, Some(def))) = inspect_body(&path, text) else {
                return;
            };
            if view.body_error.is_some() {
                return;
            }
            let _ = install_loaded(world, view, Some(def), text);
        }
        crate::dsp::reload::ReloadClass::Conflict => {
            if let Some(mut panel) = world.get_resource_mut::<AudioPatchPanel>() {
                panel.reload.observe(crate::dsp::reload::ReloadClass::Conflict);
                panel.last_disk = disk.to_vec();
            }
        }
    }
}

/// Installs the stored disk copy of a patch conflict as one undoable file write.
/// A body that does not decode leaves the prompt in place.
pub(crate) fn take_patch_theirs(world: &mut World) {
    let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
        return;
    };
    if !panel.reload.conflict() {
        return;
    }
    let disk = panel.last_disk.clone();
    let saved = panel.saved.clone();
    let path = panel
        .view
        .as_ref()
        .map(|view| view.path.clone())
        .unwrap_or_default();
    let Some(source) = panel.source.clone() else {
        return;
    };
    let Ok(text) = std::str::from_utf8(&disk) else {
        return;
    };
    let Ok((view, Some(def))) = inspect_body(&path, text) else {
        return;
    };
    if view.body_error.is_some() {
        return;
    }
    let Ok(before) = source.to_ron() else {
        return;
    };
    // The prompt was about `disk`; a file that changed again raises it for the newer copy.
    if let Err(message) = write_patch_over(world, &path, &[&disk, &saved], &disk) {
        tracing::warn!("audio patch take-theirs write failed: {message}");
        return;
    }
    let _ = install_loaded(world, view, Some(def), text);
    world
        .get_resource_or_insert_with::<UndoStack>(UndoStack::new)
        .push(Box::new(AudioPatchFileEdit {
            path,
            before: before.into_bytes(),
            after: disk,
            key: Some("reload".to_owned()),
        }));
}

/// Reads the open patch file once and classifies it against the editor copy.
pub(crate) fn read_open_patch_disk(world: &mut World) {
    let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
        return;
    };
    let Some(view) = panel.view.as_ref() else {
        return;
    };
    let path = view.path.clone();
    let Ok(root) = crate::agent_ext::project_root(world) else {
        return;
    };
    let Ok(full) = regia_agent::req_path::project_path_in(&root, "path", &path) else {
        return;
    };
    let Ok(text) = read_patch(&full) else {
        return;
    };
    note_patch_disk(world, text.as_bytes());
}

/// Changes one layer name in memory and marks the patch dirty. Does not write.
#[cfg(test)]
pub(crate) fn set_layer_name_unwritten(world: &mut World, index: usize, name: &str) {
    let Some(mut panel) = world.get_resource_mut::<AudioPatchPanel>() else {
        return;
    };
    let canvas = {
        let Some(source) = panel.source.as_mut() else {
            return;
        };
        let Some(layer) = source.layers.get_mut(index) else {
            return;
        };
        layer.name = name.to_owned();
        crate::dsp::canvas::patch_graph(source)
    };
    panel.canvas = Some(canvas);
    if let Some(view) = panel.view.as_mut()
        && let Some(layer) = view.layers.get_mut(index)
    {
        layer.name = name.to_owned();
    }
    panel.dirty = true;
}

/// `editor.audio_patch_open`, `editor.audio_patch_state` and `editor.audio_patch_edit`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.audio_patch_open",
                tool: "audio_patch_open",
                description: "Open a .audiopatch.ron file in the read-only Audio Patch inspector and answer its layers, \
                    bindings and the version stored in the file. The file is not written and not migrated. A body \
                    this engine cannot deserialize still answers the peeked version and body_error. Errors \
                    (data.reason): audio_patch_no_project, audio_patch_bad_path, audio_patch_not_found, \
                    audio_patch_unreadable, audio_patch_parse, audio_patch_too_large.",
                params: &[ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative path of a .audiopatch.ron file (assets/…).",
                }],
                result: "{ open, path, read_only, wrote, migrated, version, engine_version, name, bus, parameters, layers, bindings, body_error }",
                mutating: true,
                permission: Permission::Assets,
            },
            audio_patch_open as Handler,
        ),
        (
            MethodSchema {
                name: "editor.audio_patch_state",
                // ADR-5628: `audio_patch_state` is `audio.patch_state`'s tool.
                tool: "editor_audio_patch_state",
                description: "The Audio Patch inspector's view, or { open: false } when nothing is open. The same \
                    object editor.audio_patch_open answers. Does not read or write a file.",
                params: &[],
                result: "{ open: false } or the open view",
                mutating: false,
                permission: Permission::Read,
            },
            audio_patch_state as Handler,
        ),
        (
            MethodSchema {
                name: "editor.audio_patch_edit",
                tool: "audio_patch_edit",
                description: "Edit the open .audiopatch.ron file. upgrade true writes the current serializer when the stored version is older. ops is a list of set_parameter (index, and at least one of min, max, smoothing_secs) and set_layer (index, and at least one of volume_db, name), at most 32, applied all or nothing. One global undo entry. Open still does not write. Errors (data.reason): audio_patch_not_open, audio_patch_not_editable, audio_patch_needs_upgrade, audio_patch_unchanged, audio_patch_bad_op, audio_patch_bad_index, audio_patch_bad_value, audio_patch_io_failed.",
                params: &[
                    ParamSchema {
                        name: "upgrade",
                        kind: "boolean",
                        required: false,
                        description: "Write the current patch serializer when the stored version is older.",
                    },
                    ParamSchema {
                        name: "ops",
                        kind: "array",
                        required: false,
                        description: "set_parameter and set_layer edits, at most 32, applied all or nothing.",
                    },
                ],
                result: "{ wrote, version, undo_depth }",
                mutating: true,
                permission: Permission::Assets,
            },
            audio_patch_edit as Handler,
        ),
    ]
}

/// The project root the open path resolves against. Tests build a throwaway directory.
#[cfg(test)]
fn test_root(tag: &str) -> std::path::PathBuf {
    let root = regia_test_utils::unique_temp_dir(tag);
    std::fs::create_dir_all(root.join("assets")).expect("assets");
    regia_agent::confined_fs::write(root.join("Regia.toml"), "[project]\nname = \"g\"\n").expect("manifest");
    root
}

#[cfg(test)]
fn test_world(root: &Path) -> World {
    let mut world = World::new();
    world.insert_resource(crate::agent_ext::EditorProject {
        root: Some(root.to_path_buf()),
    });
    crate::agent_ext::install(&mut world);
    world
}

#[cfg(test)]
fn call(world: &mut World, method: &str, params: Value) -> Result<Value, RpcError> {
    let handler = {
        let extension = world.resource::<regia_agent::extension::AgentExtension>();
        extension
            .method(method)
            .map(|(_, handler)| handler)
            .unwrap_or_else(|| panic!("{method} is not registered"))
    };
    handler(world, &params)
}

#[cfg(test)]
fn reason(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|data| data.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
fn regia_code(err: &RpcError) -> String {
    err.data
        .as_ref()
        .and_then(|data| data.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
fn write_patch(root: &Path, rel: &str, body: &str) -> std::path::PathBuf {
    let full = root.join(rel);
    std::fs::create_dir_all(full.parent().expect("parent")).expect("dir");
    regia_agent::confined_fs::write(&full, body).expect("write");
    full
}

#[cfg(test)]
const V2: &str = r#"(
    version: 2,
    name: "open",
    bus: Some("Sfx"),
    parameters: [
        (name: "speed", min: 0.0, max: 1.0, binding: Some((component: "Rover", field: "speed"))),
    ],
    layers: [
        (name: "motor", sound: Some("audio/motor.ogg")),
    ],
)"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_builds_a_read_only_view_of_a_v2_patch() {
        let root = test_root("audio-patch-v2");
        let rel = "assets/audio/rover.audiopatch.ron";
        let full = write_patch(&root, rel, V2);
        let before = std::fs::read(&full).expect("read");
        let mut world = test_world(&root);
        let opened = call(&mut world, "editor.open_asset", json!({ "path": rel })).expect("open");
        assert_eq!(opened["kind"], json!("audio_patch"));
        assert_eq!(opened["state"]["method"], json!("editor.audio_patch_state"));
        assert_eq!(opened["state"]["field"], json!("path"));
        assert_eq!(opened["panel"], json!("DSP Graph"));
        let state = call(&mut world, "editor.audio_patch_state", json!({})).expect("state");
        assert_eq!(state["open"], json!(true));
        assert_eq!(state["path"], json!(rel));
        assert_eq!(state["read_only"], json!(true));
        assert_eq!(state["wrote"], json!(false));
        assert_eq!(state["migrated"], json!(false));
        assert_eq!(state["version"], json!(2));
        assert_eq!(state["engine_version"], json!(PATCH_VERSION));
        assert_eq!(state["name"], json!("open"));
        assert_eq!(state["layers"][0]["name"], json!("motor"));
        assert_eq!(state["layers"][0]["kind"], json!("loop"));
        assert_eq!(state["bindings"][0]["component"], json!("Rover"));
        assert_eq!(state["bindings"][0]["field"], json!("speed"));
        assert!(state["body_error"].is_null());
        assert_eq!(std::fs::read(&full).expect("after"), before);
        let lines = inspector_lines(world.resource::<AudioPatchPanel>().view().expect("view"));
        assert!(lines.iter().any(|line| line.contains("version 2")), "{lines:?}");
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(480.0, 640.0),
            )),
            ..Default::default()
        };
        let mut drawn = ctx.run_ui(raw, |ui| audio_patch_panel(ui, &world));
        drawn.textures_delta.clear();
        assert_eq!(std::fs::read(&full).expect("drawn"), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_v1_file_displays_version_1_and_is_not_migrated() {
        let root = test_root("audio-patch-v1");
        let rel = "assets/audio/old.audiopatch.ron";
        let body = r#"(
            version: 1,
            name: "old",
            parameters: [(name: "speed", min: 0.0, max: 1.0)],
            layers: [(name: "motor", sound: Some("audio/motor.ogg"))],
        )"#;
        let full = write_patch(&root, rel, body);
        let before = std::fs::read(&full).expect("read");
        let mut world = test_world(&root);
        let state = call(&mut world, "editor.audio_patch_open", json!({ "path": rel })).expect("open");
        assert_eq!(state["version"], json!(1));
        assert_eq!(state["migrated"], json!(false));
        assert_eq!(state["wrote"], json!(false));
        assert_eq!(state["engine_version"], json!(PATCH_VERSION));
        let lines = inspector_lines(world.resource::<AudioPatchPanel>().view().expect("view"));
        assert!(
            lines.iter().any(|line| line.contains("not migrated")),
            "{lines:?}"
        );
        assert_eq!(std::fs::read(&full).expect("after"), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_newer_file_is_displayed_and_not_migrated() {
        let root = test_root("audio-patch-newer");
        let future = PATCH_VERSION + 1;
        let rel = "assets/audio/future.audiopatch.ron";
        let body = format!(
            r#"(
                version: {future},
                name: "future",
                future_note: "later lane",
                parameters: [(name: "speed", min: 0.0, max: 1.0, binding: Some((component: "Rover", field: "speed")))],
                layers: [(name: "motor", sound: Some("audio/motor.ogg"))],
            )"#
        );
        let full = write_patch(&root, rel, &body);
        let before = std::fs::read(&full).expect("read");
        assert!(
            AudioPatchDef::from_ron(&body).is_err(),
            "the loader rejects a version past PATCH_VERSION; the panel must not use that path"
        );
        let mut world = test_world(&root);
        let state = call(&mut world, "editor.audio_patch_open", json!({ "path": rel })).expect("display");
        assert_eq!(state["version"], json!(future));
        assert_eq!(state["migrated"], json!(false));
        assert_eq!(state["wrote"], json!(false));
        assert_eq!(state["name"], json!("future"));
        assert_eq!(state["layers"][0]["kind"], json!("loop"));
        assert_eq!(std::fs::read(&full).expect("after"), before);

        let broken = format!(r#"(version: {future}, parameters: "no")"#);
        let broken_path = write_patch(&root, "assets/audio/broken.audiopatch.ron", &broken);
        let broken_before = std::fs::read(&broken_path).expect("read broken");
        let shown = call(
            &mut world,
            "editor.audio_patch_open",
            json!({ "path": "assets/audio/broken.audiopatch.ron" }),
        )
        .expect("peeked version still opens");
        assert_eq!(shown["version"], json!(future));
        assert!(shown["body_error"].is_string(), "{shown}");
        assert_eq!(shown["wrote"], json!(false));
        assert_eq!(shown["migrated"], json!(false));
        assert_eq!(std::fs::read(&broken_path).expect("broken after"), broken_before);
        assert_eq!(std::fs::read(&full).expect("first file untouched"), before);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_empty_document_is_audio_patch_parse_and_is_not_written() {
        let root = test_root("audio-patch-empty");
        let rel = "assets/mix.audiopatch.ron";
        let full = write_patch(&root, rel, "()");
        let before = std::fs::read(&full).expect("read");
        let mut world = test_world(&root);
        let err = call(&mut world, "editor.audio_patch_open", json!({ "path": rel })).expect_err("parse");
        assert_eq!(reason(&err), "audio_patch_parse");
        assert_eq!(regia_code(&err), "F0002");
        assert_eq!(std::fs::read(&full).expect("after"), before);
        assert!(world.resource::<AudioPatchPanel>().view().is_none());
        let state = call(&mut world, "editor.audio_patch_state", json!({})).expect("state");
        assert_eq!(state["open"], json!(false));
        assert_eq!(state["error"]["code"], json!("audio_patch_parse"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn open_refusals_use_stable_codes() {
        let mut bare = World::new();
        crate::agent_ext::install(&mut bare);
        let err = call(
            &mut bare,
            "editor.audio_patch_open",
            json!({ "path": "assets/a.audiopatch.ron" }),
        )
        .expect_err("no project");
        assert_eq!(reason(&err), "audio_patch_no_project");
        assert_eq!(regia_code(&err), "F0002");

        let root = test_root("audio-patch-codes");
        let mut world = test_world(&root);
        let err = call(&mut world, "editor.audio_patch_open", json!({})).expect_err("missing");
        assert_eq!(reason(&err), "audio_patch_bad_path");
        let err = call(
            &mut world,
            "editor.audio_patch_open",
            json!({ "path": "assets/notes.txt" }),
        )
        .expect_err("suffix");
        assert_eq!(reason(&err), "audio_patch_bad_path");
        let err = call(
            &mut world,
            "editor.audio_patch_open",
            json!({ "path": "assets/missing.audiopatch.ron" }),
        )
        .expect_err("missing file");
        assert_eq!(reason(&err), "audio_patch_not_found");
        assert_eq!(regia_code(&err), "F0003");
        let garbage = root.join("assets/garbage.audiopatch.ron");
        std::fs::write(&garbage, [0xff, 0xfe]).expect("bytes");
        let err = call(
            &mut world,
            "editor.audio_patch_open",
            json!({ "path": "assets/garbage.audiopatch.ron" }),
        )
        .expect_err("utf8");
        assert_eq!(reason(&err), "audio_patch_unreadable");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn dispatcher_routes_audio_patch_only_to_this_panel() {
        let rows: Vec<_> = crate::asset_open::OPEN_KINDS
            .iter()
            .filter(|kind| kind.suffixes.contains(&".audiopatch.ron"))
            .collect();
        assert_eq!(rows.len(), 1, "one row owns .audiopatch.ron");
        let kind = rows[0];
        assert_eq!(kind.name, "audio_patch");
        assert_eq!(kind.panel, Some(crate::shell::Panel::DspGraph));
        match kind.route {
            crate::asset_open::OpenRoute::Method {
                method,
                key,
                under_assets,
            } => {
                assert_eq!(method, "editor.audio_patch_open");
                assert_eq!(key, "path");
                assert!(!under_assets);
            }
            other => panic!("audio_patch route is {other:?}"),
        }
        assert_eq!(kind.state, Some(("editor.audio_patch_state", "path")));
        assert_eq!(
            crate::asset_open::kind_of("assets/audio/rover.audiopatch.ron").map(|kind| kind.name),
            Some("audio_patch")
        );

        let root = test_root("audio-patch-route");
        let rel = "assets/audio/rover.audiopatch.ron";
        write_patch(&root, rel, V2);
        let mut world = test_world(&root);
        let opened = call(&mut world, "editor.open_asset", json!({ "path": rel })).expect("open");
        assert_eq!(opened["kind"], json!("audio_patch"));
        let state = call(&mut world, "editor.audio_patch_state", json!({})).expect("state");
        assert_eq!(state["path"], json!(rel));
        let panel = world.resource::<AudioPatchPanel>();
        assert_eq!(panel.view().map(|view| view.path.as_str()), Some(rel));
        let names = call(&mut world, "editor.asset_kinds", json!({})).expect("kinds");
        let owned: Vec<_> = names["open"]
            .as_array()
            .expect("open")
            .iter()
            .filter(|row| {
                row["suffixes"]
                    .as_array()
                    .is_some_and(|suffixes| suffixes.iter().any(|suffix| suffix == ".audiopatch.ron"))
            })
            .collect();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0]["kind"], json!("audio_patch"));
        assert_eq!(owned[0]["panel"], json!("DSP Graph"));
        assert_eq!(owned[0]["state"]["method"], json!("editor.audio_patch_state"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `book/agents/content-browser.md` is the agent page for `editor.open_asset`. The dispatcher
    /// answers kind `audio_patch`. The page must name that row and must not call the suffix
    /// `asset_kind_unknown`.
    #[test]
    fn the_content_browser_page_routes_an_audio_patch_to_this_inspector() {
        let page = include_str!("../../../book/agents/content-browser.md");
        let mut problems = Vec::new();
        if !page.contains("| `audio_patch` |") {
            problems.push("the open table has no `audio_patch` row");
        }
        if !page.contains("editor.audio_patch_open") {
            problems.push("the page does not name editor.audio_patch_open");
        }
        if !page.contains("editor.audio_patch_state") {
            problems.push("the page does not name editor.audio_patch_state");
        }
        if page.contains("answers `asset_kind_unknown`") {
            problems.push("still says an audio patch answers asset_kind_unknown");
        }
        if page.contains("also an audio patch") {
            problems.push("the unknown-kind row still names an audio patch");
        }
        assert!(
            problems.is_empty(),
            "book/agents/content-browser.md disagrees with editor.open_asset: {problems:?}"
        );
    }

    /// MCP lists one tool per name. `host_tools` drops an editor method whose tool a built-in
    /// method already uses (ADR-5628: built-in tool names win). `audio.patch_state` already owns
    /// `audio_patch_state`, so `editor.audio_patch_state` never becomes a tool and a call of that
    /// tool name runs the runtime method.
    #[test]
    fn the_inspector_tools_are_not_built_in_tool_names() {
        let registered = methods();
        let mut problems = Vec::new();
        for name in [
            "editor.audio_patch_open",
            "editor.audio_patch_state",
            "editor.audio_patch_edit",
        ] {
            let Some((schema, _)) = registered.iter().find(|(schema, _)| schema.name == name) else {
                problems.push(format!("{name} is not registered"));
                continue;
            };
            if schema.tool.is_empty() {
                problems.push(format!("{name} has no MCP tool name"));
                continue;
            }
            if let Some(existing) = regia_agent::schema::method_by_tool(schema.tool) {
                problems.push(format!(
                    "{name} tool `{}` is already built-in method {} (MCP drops the editor method)",
                    schema.tool, existing.name
                ));
            }
        }
        assert!(
            problems.is_empty(),
            "the Audio Patch inspector is not an MCP tool: {problems:?}"
        );
    }

    /// ADR-10464 opens `.audiopatch.ron` as kind `audio_patch`. Spec 19 still says an audio patch
    /// has no panel, in the sentence that describes what `editor.open_asset` opens.
    #[test]
    fn the_editor_spec_names_the_audio_patch_inspector() {
        let spec = include_str!("../../../docs/specs/19-editor.md");
        let flat = spec.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut problems = Vec::new();
        if flat.contains("an audio patch has no panel") {
            problems.push("still says an audio patch has no panel");
        }
        if !flat.contains(".audiopatch.ron") {
            problems.push("does not name the .audiopatch.ron suffix");
        }
        assert!(
            problems.is_empty(),
            "docs/specs/19-editor.md disagrees with the audio patch dispatcher: {problems:?}"
        );
    }

    #[test]
    fn audio_patch_edit_refuses_an_older_file_until_upgrade_and_then_undoes() {
        let root = test_root("audio-patch-upgrade");
        let rel = "assets/audio/rover.audiopatch.ron";
        let full = write_patch(&root, rel, V2);
        let before = std::fs::read(&full).expect("read");
        let mut world = test_world(&root);
        call(&mut world, "editor.audio_patch_open", json!({ "path": rel })).expect("open");
        let err = call(&mut world, "editor.audio_patch_edit", json!({})).expect_err("needs upgrade");
        assert_eq!(reason(&err), "audio_patch_needs_upgrade");
        assert_eq!(regia_code(&err), "F0002");
        assert_eq!(std::fs::read(&full).expect("untouched"), before);
        assert!(world.get_resource::<UndoStack>().is_none());
        let edited =
            call(&mut world, "editor.audio_patch_edit", json!({ "upgrade": true })).expect("upgrade");
        assert_eq!(edited["wrote"], json!(true));
        assert_eq!(edited["version"], json!(PATCH_VERSION));
        assert_eq!(edited["undo_depth"], json!(1));
        let written = std::fs::read_to_string(&full).expect("written");
        assert_ne!(written.as_bytes(), before.as_slice());
        let def = AudioPatchDef::from_ron(&written).expect("current serializer");
        assert_eq!(def.version, PATCH_VERSION);
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        world.insert_resource(stack);
        assert_eq!(std::fs::read(&full).expect("restored"), before);
        let state = call(&mut world, "editor.audio_patch_state", json!({})).expect("state");
        assert_eq!(state["version"], json!(2));
        assert_eq!(state["wrote"], json!(false));
        assert_eq!(state["migrated"], json!(false));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn audio_patch_edit_coalesces_one_parameter_and_reports_unchanged() {
        let root = test_root("audio-patch-coalesce");
        let rel = "assets/audio/rover.audiopatch.ron";
        let current = AudioPatchDef::from_ron(V2)
            .expect("migrate")
            .to_ron()
            .expect("serialize");
        let full = write_patch(&root, rel, &current);
        let mut world = test_world(&root);
        let shape =
            call(&mut world, "editor.audio_patch_edit", json!({ "upgrade": "no" })).expect_err("shape");
        assert_eq!(reason(&shape), "audio_patch_bad_op");
        call(&mut world, "editor.audio_patch_open", json!({ "path": rel })).expect("open");
        let same = call(&mut world, "editor.audio_patch_edit", json!({})).expect_err("unchanged");
        assert_eq!(reason(&same), "audio_patch_unchanged");
        assert!(world.get_resource::<UndoStack>().is_none());
        let first = call(
            &mut world,
            "editor.audio_patch_edit",
            json!({ "ops": [{ "op": "set_parameter", "index": 0, "max": 2.0 }] }),
        )
        .expect("max 2");
        assert_eq!(first["undo_depth"], json!(1));
        let second = call(
            &mut world,
            "editor.audio_patch_edit",
            json!({ "ops": [{ "op": "set_parameter", "index": 0, "max": 3.0 }] }),
        )
        .expect("max 3");
        assert_eq!(second["undo_depth"], json!(1), "the same parameter coalesces");
        let mut stack = world.remove_resource::<UndoStack>().expect("stack");
        assert!(stack.undo(&mut world));
        world.insert_resource(stack);
        assert_eq!(std::fs::read_to_string(&full).expect("restored"), current);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
        assert!(regia_agent::guide_mentions("editor.audio_patch_edit"));
        assert!(
            regia_agent::toolsets::memberships("editor.audio_patch_edit")
                .iter()
                .any(|group| group == "audio")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// An edit is refused while the file differs from the copy that was opened, and the prompt
    /// decides: Keep mine lets the next edit write.
    #[test]
    fn audio_patch_edit_never_overwrites_an_external_change() {
        let root = test_root("audio-patch-external");
        let rel = "assets/audio/rover.audiopatch.ron";
        let current = AudioPatchDef::from_ron(V2)
            .expect("migrate")
            .to_ron()
            .expect("serialize");
        let full = write_patch(&root, rel, &current);
        let external = current.replacen("motor", "external", 1);
        let max = |world: &mut World, max: f64| {
            call(
                world,
                "editor.audio_patch_edit",
                json!({ "ops": [{ "op": "set_parameter", "index": 0, "max": max }] }),
            )
        };
        let mut world = test_world(&root);
        call(&mut world, "editor.audio_patch_open", json!({ "path": rel })).expect("open");
        std::fs::write(&full, &external).expect("external edit");
        let refused = max(&mut world, 2.0).expect_err("the file changed on disk");
        assert_eq!(reason(&refused), "audio_patch_io_failed");
        assert!(refused.message.contains("changed on disk"), "{}", refused.message);
        assert!(patch_conflict(&world));
        assert_eq!(std::fs::read_to_string(&full).expect("disk"), external);
        assert!(world.get_resource::<UndoStack>().is_none());

        keep_patch_mine(&mut world);
        max(&mut world, 2.0).expect("keep mine writes over the seen disk copy");
        let mine = std::fs::read_to_string(&full).expect("disk");
        assert!(!mine.contains("external"), "{mine}");
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(
            std::fs::read_to_string(&full).expect("disk"),
            external,
            "undo restores the bytes the edit replaced"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Undo, redo and Take theirs also leave a file alone that changed since they were recorded.
    #[test]
    fn audio_patch_undo_and_take_theirs_never_overwrite_an_external_change() {
        let root = test_root("audio-patch-undo-external");
        let rel = "assets/audio/rover.audiopatch.ron";
        let current = AudioPatchDef::from_ron(V2)
            .expect("migrate")
            .to_ron()
            .expect("serialize");
        let full = write_patch(&root, rel, &current);
        let external = current.replacen("motor", "external", 1);
        let mut world = test_world(&root);
        call(&mut world, "editor.audio_patch_open", json!({ "path": rel })).expect("open");
        call(
            &mut world,
            "editor.audio_patch_edit",
            json!({ "ops": [{ "op": "set_parameter", "index": 0, "max": 2.0 }] }),
        )
        .expect("edit");
        std::fs::write(&full, &external).expect("external edit");
        crate::command::undo_world(&mut world);
        assert_eq!(std::fs::read_to_string(&full).expect("disk"), external);
        assert!(patch_conflict(&world));

        let newer = current.replacen("motor", "newer", 1);
        std::fs::write(&full, &newer).expect("second external edit");
        take_patch_theirs(&mut world);
        assert_eq!(std::fs::read_to_string(&full).expect("disk"), newer);
        assert!(patch_conflict(&world), "the newer copy raises the prompt again");
        take_patch_theirs(&mut world);
        assert!(!patch_conflict(&world));
        let state = call(&mut world, "editor.audio_patch_state", json!({})).expect("state");
        assert_eq!(state["layers"][0]["name"], json!("newer"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
