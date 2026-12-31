// SPDX-License-Identifier: MPL-2.0
//! Pins in the Live Tuning dock (ADR-16404).
//!
//! A pin is a user preset in an editor-owned `.tune.ron`. The preset name is the pin id,
//! the value key is `v`, and the note is the binding (widget, target, label, range, type,
//! and the field, script property, or setting it writes). There is no second file format.
//! Stopping play keeps nothing until the user clicks Keep.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_ecs::reflect::{GetPath, PartialReflect};
use regia_framework::settings::GameSettings;
use regia_script_lua::{LuaComponent, LuaValue};
use regia_tune::{
    DialKind, DialSpec, FilePresetKind, FileValue, MAX_LABEL_LEN, MAX_NOTE_LEN, TuneFile, TuneFilePreset,
    TuneSet, TuneSource, TuneValue, parse_tune, to_canonical,
};
use serde_json::{Value, json};

use crate::command::{CommandError, CommandGroup, EditorCommand, SetProperty, apply_and_push};
use crate::viewport_agent::Handler;

const JOURNAL_CAP: usize = 256;
const PIN_GROUP: &str = "PIN";
const VALUE_KEY: &str = "v";
const FROM_EDIT: &str = "edit";
const FROM_PLAY: &str = "play";
const FROM_KEEP: &str = "keep";
const FROM_PIN: &str = "pin";
const FROM_UNPIN: &str = "unpin";

/// What the first Stop does while play still holds tuning changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopDecision {
    /// Show Keep / Discard and leave play running.
    Offer,
    /// The offer is already open: drop the changes and stop.
    Discard,
    /// Nothing differs: stop immediately.
    Stop,
}

/// `offer_open` wins, including when the count has since dropped to zero.
#[must_use]
pub(crate) fn stop_decision(offer_open: bool, changed: usize) -> StopDecision {
    if offer_open {
        StopDecision::Discard
    } else if changed > 0 {
        StopDecision::Offer
    } else {
        StopDecision::Stop
    }
}

/// Slider or two-state switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinWidget {
    Slider,
    Toggle,
}

/// Where a pin reads and writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinTarget {
    Field,
    Lua,
    Setting,
}

/// Number or switch stored in the pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PinTy {
    F32,
    F64,
    I32,
    Bool,
}

/// One pinned dial. `saved` is the value at pin time. `play` is the play-world override.
#[derive(Clone, Debug)]
struct PinDial {
    id: String,
    label: String,
    widget: PinWidget,
    target: PinTarget,
    guid: String,
    component: String,
    path: String,
    min: f64,
    max: f64,
    step: f64,
    unit: String,
    ty: PinTy,
    saved: f64,
    play: Option<f64>,
}

/// One local pin edit. `step` counts edits in this editor session, not wall time.
#[derive(Clone, Debug)]
struct PinJournal {
    step: u64,
    id: String,
    old: String,
    new: String,
    from: String,
}

/// Editor-owned pins, their file, and the in-memory journal.
#[derive(Resource, Clone, Default)]
pub(crate) struct LivePins {
    pins: Vec<PinDial>,
    journal: Vec<PinJournal>,
    path: Option<PathBuf>,
    step: u64,
    other: Vec<TuneFilePreset>,
    dials: BTreeMap<String, FileValue>,
}

/// Play is still running and the user has not chosen Keep or Discard.
#[derive(Resource, Clone, Copy, Debug)]
pub(crate) struct TuneStopOffer {
    /// Pin diffs plus a tuned game session, when one is running.
    pub changed: usize,
}

/// A session patch kept with no project path to write.
#[derive(Resource, Clone, Debug)]
pub(crate) struct KeptTunePatch {
    /// Canonical patch text.
    pub text: String,
    /// Path written, when one was given.
    pub path: Option<PathBuf>,
}

impl KeptTunePatch {
    /// Where the patch sits, and how many bytes it holds.
    pub(crate) fn summary(&self) -> String {
        let place = self
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "memory".to_string());
        format!("{place} ({} bytes)", self.text.len())
    }
}

/// Restores the pin resource. The level document is unchanged.
struct StorePins {
    before: Option<LivePins>,
    after: LivePins,
}

impl EditorCommand for StorePins {
    fn apply(&mut self, world: &mut World) {
        world.insert_resource(self.after.clone());
    }

    fn revert(&mut self, world: &mut World) {
        match &self.before {
            Some(pins) => {
                world.insert_resource(pins.clone());
            }
            None => {
                world.remove_resource::<LivePins>();
            }
        }
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Store live pins".to_string()
    }

    fn changes_level_state(&self) -> bool {
        false
    }
}

/// Replaces `GameSettings`. Settings are not the level document.
struct ReplaceSettings {
    old: GameSettings,
    new: GameSettings,
}

impl EditorCommand for ReplaceSettings {
    fn changes_nothing(&self) -> bool {
        self.old == self.new
    }

    fn apply(&mut self, world: &mut World) {
        world.insert_resource(self.new.clone());
    }

    fn revert(&mut self, world: &mut World) {
        world.insert_resource(self.old.clone());
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn description(&self) -> String {
        "Replace settings".to_string()
    }

    fn changes_level_state(&self) -> bool {
        false
    }
}

/// Fields the agent or a menu passes when creating a pin.
struct PinInput {
    id: Option<String>,
    label: String,
    target: PinTarget,
    widget: Option<PinWidget>,
    guid: String,
    component: String,
    path: String,
    min: Option<f64>,
    max: Option<f64>,
    step: Option<f64>,
    unit: String,
    value: Option<f64>,
    ty: Option<PinTy>,
    file: Option<String>,
    /// A menu with no project keeps the pin in memory. An agent call does not.
    memory_ok: bool,
}

fn binding_key(target: PinTarget, guid: &str, component: &str, path: &str) -> String {
    format!("{target:?}|{guid}|{component}|{path}")
}

fn pin_key(pin: &PinDial) -> String {
    binding_key(pin.target, &pin.guid, &pin.component, &pin.path)
}

fn valid_pin_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'.')
}

fn plain_text(text: &str, what: &str) -> Result<(), RpcError> {
    if text.chars().any(|ch| ch.is_control() || ch == '\t') {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            format!("{what} contains a tab or a control character"),
            "remove tabs and newlines from that field",
        ));
    }
    Ok(())
}

fn fmt_num(number: f64) -> String {
    if number.is_finite() && number.fract() == 0.0 && number.abs() < 1e15 {
        format!("{}", number as i64)
    } else {
        format!("{number:?}")
    }
}

fn fmt_stored(ty: PinTy, value: f64) -> String {
    if ty == PinTy::Bool {
        if value != 0.0 {
            "true".to_string()
        } else {
            "false".to_string()
        }
    } else {
        fmt_num(value)
    }
}

fn file_value(ty: PinTy, value: f64) -> FileValue {
    match ty {
        PinTy::Bool => FileValue::Bool(value != 0.0),
        PinTy::I32 => FileValue::Int(value.round() as i64),
        PinTy::F32 | PinTy::F64 => {
            if value.is_finite() && value.fract() == 0.0 && value.abs() < 1e15 {
                FileValue::Int(value as i64)
            } else {
                FileValue::Float(value as f32)
            }
        }
    }
}

fn saved_of(ty: PinTy, value: &FileValue) -> Result<f64, RpcError> {
    let mismatch = || {
        crate::live_tuning::tune_err(
            "tune_format",
            "a pin value does not match its type",
            "the value key v must match the note type",
        )
    };
    match (ty, value) {
        (PinTy::Bool, FileValue::Bool(bit)) => Ok(if *bit { 1.0 } else { 0.0 }),
        (PinTy::Bool, _) => Err(mismatch()),
        (_, FileValue::Bool(_)) => Err(mismatch()),
        (_, FileValue::Int(number)) => Ok(*number as f64),
        (_, FileValue::Float(number)) => Ok(f64::from(*number)),
    }
}

fn encode_note(pin: &PinDial) -> String {
    let widget = match pin.widget {
        PinWidget::Slider => "slider",
        PinWidget::Toggle => "toggle",
    };
    let target = match pin.target {
        PinTarget::Field => "field",
        PinTarget::Lua => "lua",
        PinTarget::Setting => "setting",
    };
    let ty = match pin.ty {
        PinTy::F32 => "f32",
        PinTy::F64 => "f64",
        PinTy::I32 => "i32",
        PinTy::Bool => "bool",
    };
    let payload = match pin.target {
        PinTarget::Setting => pin.path.clone(),
        PinTarget::Field | PinTarget::Lua => format!("{}\t{}\t{}", pin.guid, pin.component, pin.path),
    };
    format!(
        "{widget}\t{target}\t{}\t{}\t{}\t{}\t{}\t{ty}\t{payload}",
        pin.label,
        fmt_num(pin.min),
        fmt_num(pin.max),
        fmt_num(pin.step),
        pin.unit,
    )
}

fn decode_note(note: &str) -> Result<Option<PinDial>, RpcError> {
    let pin_note = note.starts_with("slider\t") || note.starts_with("toggle\t");
    if !pin_note {
        return Ok(None);
    }
    let parts: Vec<&str> = note.splitn(9, '\t').collect();
    if parts.len() != 9 {
        return Err(crate::live_tuning::tune_err(
            "tune_format",
            "a pin note is missing a field",
            "a pin note has widget, target, label, min, max, step, unit, type, and payload",
        ));
    }
    let widget = match parts[0] {
        "slider" => PinWidget::Slider,
        "toggle" => PinWidget::Toggle,
        _ => {
            return Err(crate::live_tuning::tune_err(
                "tune_format",
                "a pin widget is not slider or toggle",
                "the note starts with slider or toggle",
            ));
        }
    };
    let target = match parts[1] {
        "field" => PinTarget::Field,
        "lua" => PinTarget::Lua,
        "setting" => PinTarget::Setting,
        _ => {
            return Err(crate::live_tuning::tune_err(
                "tune_format",
                "a pin target is not field, lua, or setting",
                "the second note field is the target",
            ));
        }
    };
    let ty = match parts[7] {
        "f32" => PinTy::F32,
        "f64" => PinTy::F64,
        "i32" => PinTy::I32,
        "bool" => PinTy::Bool,
        _ => {
            return Err(crate::live_tuning::tune_err(
                "tune_format",
                "a pin type is not f32, f64, i32, or bool",
                "the type field is one of those four",
            ));
        }
    };
    let min = parse_note_num(parts[3])?;
    let max = parse_note_num(parts[4])?;
    let step = parse_note_num(parts[5])?;
    let (guid, component, path) = split_payload(target, parts[8])?;
    Ok(Some(PinDial {
        id: String::new(),
        label: parts[2].to_owned(),
        widget,
        target,
        guid,
        component,
        path,
        min,
        max,
        step,
        unit: parts[6].to_owned(),
        ty,
        saved: 0.0,
        play: None,
    }))
}

fn parse_note_num(text: &str) -> Result<f64, RpcError> {
    let number: f64 = text.parse().map_err(|_| {
        crate::live_tuning::tune_err(
            "tune_format",
            "a pin range is not a number",
            "min, max, and step are decimal numbers",
        )
    })?;
    if number.is_finite() {
        Ok(number)
    } else {
        Err(crate::live_tuning::tune_err(
            "tune_format",
            "a pin range is not finite",
            "min, max, and step are finite numbers",
        ))
    }
}

fn split_payload(target: PinTarget, payload: &str) -> Result<(String, String, String), RpcError> {
    if target == PinTarget::Setting {
        if payload.is_empty() {
            return Err(crate::live_tuning::tune_err(
                "tune_format",
                "a setting pin has no path",
                "the payload is the settings path",
            ));
        }
        return Ok((String::new(), String::new(), payload.to_owned()));
    }
    let parts: Vec<&str> = payload.splitn(3, '\t').collect();
    if parts.len() != 3 || parts[0].is_empty() {
        return Err(crate::live_tuning::tune_err(
            "tune_format",
            "a pin payload is missing the entity or the field",
            "the payload is guid, component, and path",
        ));
    }
    Ok((parts[0].to_owned(), parts[1].to_owned(), parts[2].to_owned()))
}

fn split_file(file: &TuneFile) -> Result<(Vec<PinDial>, Vec<TuneFilePreset>), RpcError> {
    let mut pins = Vec::new();
    let mut other = Vec::new();
    for preset in &file.presets {
        match decode_note(&preset.note)? {
            Some(mut pin) => {
                if !valid_pin_id(&preset.name) {
                    return Err(crate::live_tuning::tune_err(
                        "tune_format",
                        "a pin id is not a dial id of at most 64 bytes",
                        "use letters, digits, '_' and '.'",
                    ));
                }
                if pins.iter().any(|have: &PinDial| have.id == preset.name)
                    || other.iter().any(|have: &TuneFilePreset| have.name == preset.name)
                {
                    return Err(crate::live_tuning::tune_err(
                        "tune_format",
                        "a pin id is already used",
                        "pin ids are unique in the file",
                    ));
                }
                let value = preset.values.get(VALUE_KEY).ok_or_else(|| {
                    crate::live_tuning::tune_err(
                        "tune_format",
                        "a pin preset has no value v",
                        "the preset values map stores the baseline under v",
                    )
                })?;
                pin.id = preset.name.clone();
                pin.saved = saved_of(pin.ty, value)?;
                pins.push(pin);
            }
            None => {
                if pins.iter().any(|have| have.id == preset.name) {
                    return Err(crate::live_tuning::tune_err(
                        "tune_format",
                        "a pin id is already used",
                        "pin ids are unique in the file",
                    ));
                }
                other.push(preset.clone());
            }
        }
    }
    Ok((pins, other))
}

fn canonical_text(pins: &LivePins) -> Result<String, RpcError> {
    let mut presets = pins.other.clone();
    for pin in &pins.pins {
        let mut values = BTreeMap::new();
        values.insert(VALUE_KEY.to_owned(), file_value(pin.ty, pin.saved));
        let note = encode_note(pin);
        if note.len() > MAX_NOTE_LEN {
            return Err(crate::live_tuning::tune_err(
                "tune_format",
                "a pin note is longer than 512 bytes",
                "shorten the label, unit, or path",
            ));
        }
        presets.push(TuneFilePreset {
            name: pin.id.clone(),
            kind: FilePresetKind::User,
            note,
            values,
        });
    }
    let file = TuneFile {
        dials: pins.dials.clone(),
        presets,
    };
    to_canonical(&file).map_err(crate::live_tuning::tune_from)
}

fn push_journal(pins: &mut LivePins, id: &str, old: &str, new: &str, from: &str) {
    pins.step = pins.step.saturating_add(1);
    pins.journal.push(PinJournal {
        step: pins.step,
        id: id.to_owned(),
        old: old.to_owned(),
        new: new.to_owned(),
        from: from.to_owned(),
    });
    if pins.journal.len() > JOURNAL_CAP {
        let extra = pins.journal.len() - JOURNAL_CAP;
        pins.journal.drain(0..extra);
    }
}

fn project_root(world: &World) -> Option<PathBuf> {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
}

fn default_pin_path(root: &Path) -> PathBuf {
    root.join("config").join("live_pins.tune.ron")
}

fn load_file(world: &mut World, path: &Path) -> Result<(), RpcError> {
    let bytes = std::fs::read(path).map_err(|err| {
        crate::live_tuning::tune_err(
            "tune_io",
            format!("reading {}: {err}", path.display()),
            "check that the pin file is readable",
        )
    })?;
    let text = String::from_utf8(bytes).map_err(|_| {
        crate::live_tuning::tune_err(
            "tune_format",
            "the pin file is not UTF-8",
            "write the file as UTF-8 .tune.ron",
        )
    })?;
    let parsed = parse_tune(&text).map_err(crate::live_tuning::tune_from)?;
    let (pins, other) = split_file(&parsed)?;
    let step = world
        .get_resource::<LivePins>()
        .map(|have| have.step)
        .unwrap_or(0);
    world.insert_resource(LivePins {
        pins,
        journal: Vec::new(),
        path: Some(path.to_path_buf()),
        step,
        other,
        dials: parsed.dials,
    });
    Ok(())
}

fn load_if_empty(world: &mut World) {
    let idle = match world.get_resource::<LivePins>() {
        Some(pins) => pins.pins.is_empty() && pins.path.is_none(),
        None => true,
    };
    if !idle {
        return;
    }
    let Some(root) = project_root(world) else {
        return;
    };
    let path = default_pin_path(&root);
    if path.is_file()
        && let Err(err) = load_file(world, &path)
    {
        tracing::warn!(target: "regia_editor", "live pins: {}", err.message);
    }
}

fn bind_path(world: &mut World, file: Option<&str>) -> Result<PathBuf, RpcError> {
    if let Some(file) = file {
        crate::live_tuning::check_tune_path(file)?;
        let path = PathBuf::from(file);
        return adopt_path(world, path);
    }
    if let Some(path) = world
        .get_resource::<LivePins>()
        .and_then(|pins| pins.path.clone())
    {
        return Ok(path);
    }
    let Some(root) = project_root(world) else {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "Open a project before saving.",
            "open a project or pass file",
        ));
    };
    adopt_path(world, default_pin_path(&root))
}

fn adopt_path(world: &mut World, path: PathBuf) -> Result<PathBuf, RpcError> {
    let (current, empty) = match world.get_resource::<LivePins>() {
        Some(pins) => (pins.path.clone(), pins.pins.is_empty()),
        None => (None, true),
    };
    if let Some(current) = current
        && current != path
        && !empty
    {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "a different pin file is already open",
            "keep using the open file, or unpin every dial first",
        ));
    }
    if empty && path.is_file() {
        load_file(world, &path)?;
    }
    Ok(path)
}

fn playing(world: &World) -> bool {
    world
        .get_resource::<crate::pie::PieStatus>()
        .and_then(|status| status.mode)
        .is_some()
}

fn entity_by_guid(world: &World, guid: &str) -> Option<Entity> {
    let parsed = guid.parse::<regia_core::id::Guid>().ok()?;
    world.iter_entities().find_map(|entity| {
        entity
            .get::<regia_scene::components::EntityGuid>()
            .filter(|have| have.0 == parsed)
            .map(|_| entity.id())
    })
}

fn guid_text(world: &World, entity: Entity) -> Option<String> {
    world
        .get::<regia_scene::components::EntityGuid>(entity)
        .map(|guid| guid.0.to_string())
}

fn command_err(err: CommandError) -> RpcError {
    let code = match &err {
        CommandError::NoSuchEntity(_) => "tune_entity_missing",
        CommandError::NoSuchPath(_, _) => "tune_type_mismatch",
        _ => "tune_bad_target",
    };
    crate::live_tuning::tune_err(code, err.to_string(), "check the entity, component, and field")
}

fn number_of(value: &dyn PartialReflect) -> Result<(PinTy, f64), RpcError> {
    if let Some(number) = value.try_downcast_ref::<f32>() {
        Ok((PinTy::F32, f64::from(*number)))
    } else if let Some(number) = value.try_downcast_ref::<f64>() {
        Ok((PinTy::F64, *number))
    } else if let Some(number) = value.try_downcast_ref::<i32>() {
        Ok((PinTy::I32, f64::from(*number)))
    } else if let Some(bit) = value.try_downcast_ref::<bool>() {
        Ok((PinTy::Bool, if *bit { 1.0 } else { 0.0 }))
    } else {
        Err(crate::live_tuning::tune_err(
            "tune_type_mismatch",
            "that field is not an f32, f64, i32, or bool",
            "pin a number field or a bool, such as translation.x",
        ))
    }
}

fn boxed_number(ty: PinTy, value: f64) -> Box<dyn PartialReflect> {
    match ty {
        PinTy::F32 => Box::new(value as f32),
        PinTy::F64 => Box::new(value),
        PinTy::I32 => Box::new(value.round() as i32),
        PinTy::Bool => Box::new(value != 0.0),
    }
}

fn read_field_number(world: &World, pin: &PinDial) -> Result<f64, RpcError> {
    let entity = entity_by_guid(world, &pin.guid).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_entity_missing",
            "no entity has that guid",
            "the entity must be in this world",
        )
    })?;
    let value =
        crate::command::read_property(world, entity, &pin.component, &pin.path).map_err(command_err)?;
    let (ty, number) = number_of(value.as_ref())?;
    if ty != pin.ty && !(matches!(ty, PinTy::F32 | PinTy::F64) && matches!(pin.ty, PinTy::F32 | PinTy::F64)) {
        return Err(crate::live_tuning::tune_err(
            "tune_type_mismatch",
            "the field type does not match the pin",
            "pin the field again",
        ));
    }
    Ok(number)
}

fn read_lua_number(world: &World, pin: &PinDial) -> Result<f64, RpcError> {
    let entity = entity_by_guid(world, &pin.guid).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_entity_missing",
            "no entity has that guid",
            "the entity must be in this world",
        )
    })?;
    let component = world.get::<LuaComponent>(entity).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_bad_target",
            "the entity has no script component",
            "add the script component before pinning it",
        )
    })?;
    if component.decl != pin.component {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_target",
            "the script component name does not match",
            "pass the declaration name as component",
        ));
    }
    match component.props.get(&pin.path) {
        Some(LuaValue::Number(number)) if pin.ty != PinTy::Bool => Ok(*number),
        Some(LuaValue::Bool(bit)) if pin.ty == PinTy::Bool => Ok(if *bit { 1.0 } else { 0.0 }),
        Some(_) => Err(crate::live_tuning::tune_err(
            "tune_type_mismatch",
            "that script property is not a number or a bool",
            "pin a number or bool property",
        )),
        None => Err(crate::live_tuning::tune_err(
            "tune_bad_target",
            "the script component has no property of that name",
            "pass the property name as path",
        )),
    }
}

fn read_setting_number(world: &World, pin: &PinDial) -> Result<f64, RpcError> {
    let settings = world.get_resource::<GameSettings>().ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_bad_target",
            "game settings are not loaded",
            "open a project that has settings",
        )
    })?;
    let field = settings.reflect_path(pin.path.as_str()).map_err(|_| {
        crate::live_tuning::tune_err(
            "tune_bad_target",
            "that settings path does not exist",
            "pass a reflect path such as input.sensitivity",
        )
    })?;
    let (ty, number) = number_of(field)?;
    if ty != pin.ty {
        return Err(crate::live_tuning::tune_err(
            "tune_type_mismatch",
            "the setting type does not match the pin",
            "pin the setting again",
        ));
    }
    Ok(number)
}

fn read_live(world: &World, pin: &PinDial) -> Result<f64, RpcError> {
    match pin.target {
        PinTarget::Field => read_field_number(world, pin),
        PinTarget::Lua => read_lua_number(world, pin),
        PinTarget::Setting => read_setting_number(world, pin),
    }
}

fn lua_stored(ty: PinTy, value: f64) -> LuaValue {
    if ty == PinTy::Bool {
        LuaValue::Bool(value != 0.0)
    } else {
        LuaValue::Number(value)
    }
}

fn capture_field(world: &World, pin: &PinDial, value: f64) -> Result<SetProperty, RpcError> {
    let entity = entity_by_guid(world, &pin.guid).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_entity_missing",
            "no entity has that guid",
            "the entity must be in this world",
        )
    })?;
    SetProperty::capture(
        world,
        entity,
        &pin.component,
        &pin.path,
        boxed_number(pin.ty, value),
    )
    .map_err(command_err)
}

fn capture_lua(world: &World, pin: &PinDial, value: f64) -> Result<SetProperty, RpcError> {
    let entity = entity_by_guid(world, &pin.guid).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_entity_missing",
            "no entity has that guid",
            "the entity must be in this world",
        )
    })?;
    let mut next = world.get::<LuaComponent>(entity).cloned().ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_bad_target",
            "the entity has no script component",
            "add the script component before pinning it",
        )
    })?;
    if next.decl != pin.component {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_target",
            "the script component name does not match",
            "pass the declaration name as component",
        ));
    }
    next.props.insert(pin.path.clone(), lua_stored(pin.ty, value));
    SetProperty::capture(world, entity, crate::lua_inspector::TYPE_PATH, "", Box::new(next))
        .map_err(command_err)
}

fn write_setting(settings: &mut GameSettings, path: &str, ty: PinTy, value: f64) -> Result<(), RpcError> {
    let field = settings.reflect_path_mut(path).map_err(|_| {
        crate::live_tuning::tune_err(
            "tune_bad_target",
            "that settings path does not exist",
            "pass a reflect path such as input.sensitivity",
        )
    })?;
    let boxed = boxed_number(ty, value);
    field.try_apply(boxed.as_ref()).map_err(|_| {
        crate::live_tuning::tune_err(
            "tune_type_mismatch",
            "the setting type does not match the pin",
            "pin the setting again",
        )
    })
}

fn capture_setting(world: &World, pin: &PinDial, value: f64) -> Result<ReplaceSettings, RpcError> {
    let old = world.get_resource::<GameSettings>().cloned().ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_bad_target",
            "game settings are not loaded",
            "open a project that has settings",
        )
    })?;
    let mut new = old.clone();
    write_setting(&mut new, &pin.path, pin.ty, value)?;
    Ok(ReplaceSettings { old, new })
}

fn seed_f32(min: f64, max: f64, value: f64) -> Result<f32, RpcError> {
    for candidate in [value, min, 0.0, max] {
        let narrow = candidate as f32;
        if !narrow.is_finite() {
            continue;
        }
        let back = f64::from(narrow);
        if back >= min && back <= max {
            return Ok(narrow);
        }
    }
    Err(crate::live_tuning::tune_err(
        "tune_out_of_range",
        "the range does not survive an f32 round trip",
        "choose a min and max that fit in f32",
    ))
}

fn whole_i32(number: f64, what: &str) -> Result<i32, RpcError> {
    if !number.is_finite()
        || number.fract() != 0.0
        || number < f64::from(i32::MIN)
        || number > f64::from(i32::MAX)
    {
        return Err(crate::live_tuning::tune_err(
            "tune_out_of_range",
            format!("{what} is not a whole i32"),
            "an i32 pin uses whole min, max, and step",
        ));
    }
    Ok(number as i32)
}

fn snap_number(ty: PinTy, min: f64, max: f64, step: f64, value: f64) -> Result<f64, RpcError> {
    if ty == PinTy::Bool {
        return Ok(if value != 0.0 { 1.0 } else { 0.0 });
    }
    if !(min.is_finite() && max.is_finite() && step.is_finite() && value.is_finite()) || min > max {
        return Err(crate::live_tuning::tune_err(
            "tune_out_of_range",
            "the value is not a finite number inside the range",
            "pass a finite min, max, step, and value",
        ));
    }
    if ty == PinTy::I32 {
        return snap_i32(min, max, step, value);
    }
    snap_f32(min, max, step, value)
}

fn snap_f32(min: f64, max: f64, step: f64, value: f64) -> Result<f64, RpcError> {
    let seed = seed_f32(min, max, value)?;
    let narrow = value as f32;
    if !narrow.is_finite() {
        return Err(crate::live_tuning::tune_err(
            "tune_out_of_range",
            "the value does not fit in f32",
            "pass a value that fits in f32",
        ));
    }
    let spec = DialSpec::new(VALUE_KEY, PIN_GROUP, DialKind::F32)
        .range(min, max)
        .step(step);
    let mut set = TuneSet::with_live_edit(true);
    set.register_f32(spec, seed)
        .map_err(crate::live_tuning::tune_from)?;
    set.set(VALUE_KEY, TuneValue::F32(narrow), TuneSource::Editor)
        .map_err(crate::live_tuning::tune_from)?;
    set.apply_pending(0);
    match set.shown(VALUE_KEY) {
        Some(TuneValue::F32(number)) => Ok(f64::from(number)),
        _ => Err(crate::live_tuning::tune_err(
            "tune_out_of_range",
            "the dial did not keep a number",
            "pass a finite value",
        )),
    }
}

fn snap_i32(min: f64, max: f64, step: f64, value: f64) -> Result<f64, RpcError> {
    let _ = whole_i32(min, "min")?;
    let _ = whole_i32(max, "max")?;
    if step != 0.0 {
        let _ = whole_i32(step, "step")?;
    }
    if !value.is_finite() {
        return Err(crate::live_tuning::tune_err(
            "tune_out_of_range",
            "the value is not finite",
            "pass a finite value",
        ));
    }
    let rounded = value.round();
    if rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
        return Err(crate::live_tuning::tune_err(
            "tune_out_of_range",
            "the value is outside i32",
            "pass a value that fits in i32",
        ));
    }
    let spec = DialSpec::new(VALUE_KEY, PIN_GROUP, DialKind::I32)
        .range(min, max)
        .step(step);
    let mut set = TuneSet::with_live_edit(true);
    set.register_i32(spec, whole_i32(min, "min")?)
        .map_err(crate::live_tuning::tune_from)?;
    set.set(VALUE_KEY, TuneValue::I32(rounded as i32), TuneSource::Editor)
        .map_err(crate::live_tuning::tune_from)?;
    set.apply_pending(0);
    match set.shown(VALUE_KEY) {
        Some(TuneValue::I32(number)) => Ok(f64::from(number)),
        _ => Err(crate::live_tuning::tune_err(
            "tune_out_of_range",
            "the dial did not keep an i32",
            "pass a whole value",
        )),
    }
}

fn mint_slug(seed: &str, taken: impl Fn(&str) -> bool) -> String {
    let mut base = String::new();
    for ch in seed.chars() {
        let next = if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            ch
        } else {
            '_'
        };
        if base.len() + next.len_utf8() > 64 {
            break;
        }
        base.push(next);
    }
    if base.is_empty() {
        base = "pin".to_string();
    }
    if !taken(&base) {
        return base;
    }
    for suffix_n in 2..1000 {
        let suffix = format!("_{suffix_n}");
        let mut head = base.clone();
        while head.len() + suffix.len() > 64 {
            head.pop();
        }
        let id = format!("{head}{suffix}");
        if !taken(&id) {
            return id;
        }
    }
    "pin".to_string()
}

fn id_taken(pins: &LivePins, id: &str) -> bool {
    pins.pins.iter().any(|pin| pin.id == id) || pins.other.iter().any(|preset| preset.name == id)
}

fn resolve_id(pins: &LivePins, requested: Option<&str>, seed: &str, key: &str) -> Result<String, RpcError> {
    if let Some(existing) = pins.pins.iter().find(|pin| pin_key(pin) == key) {
        return Ok(existing.id.clone());
    }
    if let Some(id) = requested {
        if !valid_pin_id(id) {
            return Err(crate::live_tuning::tune_err(
                "tune_bad_params",
                "id must be 1 to 64 bytes of letters, digits, '_' and '.'",
                "rename the pin",
            ));
        }
        if id_taken(pins, id) {
            return Err(crate::live_tuning::tune_err(
                "tune_format",
                "that pin id is already used",
                "pick another id",
            ));
        }
        return Ok(id.to_owned());
    }
    Ok(mint_slug(seed, |id| id_taken(pins, id)))
}

fn fit_label(label: &str) -> String {
    let mut out = String::new();
    for ch in label.chars() {
        if out.len() + ch.len_utf8() > MAX_LABEL_LEN {
            break;
        }
        out.push(ch);
    }
    if out.is_empty() { "pin".to_string() } else { out }
}

fn widget_for(ty: PinTy, widget: Option<PinWidget>) -> Result<PinWidget, RpcError> {
    let widget = widget.unwrap_or(if ty == PinTy::Bool {
        PinWidget::Toggle
    } else {
        PinWidget::Slider
    });
    let bad = (widget == PinWidget::Slider && ty == PinTy::Bool)
        || (widget == PinWidget::Toggle && ty != PinTy::Bool);
    if bad {
        return Err(crate::live_tuning::tune_err(
            "tune_type_mismatch",
            "a bool pin is a toggle and a number pin is a slider",
            "match widget to the field type",
        ));
    }
    Ok(widget)
}

fn range_for(
    ty: PinTy,
    value: f64,
    min: Option<f64>,
    max: Option<f64>,
    step: Option<f64>,
) -> (f64, f64, f64) {
    if ty == PinTy::Bool {
        return (0.0, 1.0, 0.0);
    }
    let min = min.unwrap_or_else(|| value.min(0.0));
    let max = max.unwrap_or_else(|| value.max(1.0));
    let step = step.unwrap_or(0.0);
    (min, max, step)
}

fn remember_only(world: &mut World, pin: PinDial) -> Value {
    let mut pins = world.get_resource::<LivePins>().cloned().unwrap_or_default();
    let id = pin.id.clone();
    if !pins.pins.iter().any(|have| have.id == pin.id) {
        pins.pins.push(pin);
    }
    world.insert_resource(pins);
    tracing::warn!(
        target: "regia_editor",
        "live pin kept in memory; open a project to save it"
    );
    json!({ "id": id, "memory": true })
}

fn push_group(world: &mut World, label: &str, commands: Vec<Box<dyn EditorCommand>>) {
    let mut group = CommandGroup::new(label);
    for command in commands {
        group.push(command);
    }
    apply_and_push(world, group);
}

fn commit_pins(
    world: &mut World,
    before: Option<LivePins>,
    after: LivePins,
    extra: Vec<Box<dyn EditorCommand>>,
    path: Option<&Path>,
    label: &str,
) -> Result<(), RpcError> {
    let text = canonical_text(&after)?;
    let after_bytes = text.into_bytes();
    let before_bytes = match path {
        Some(path) => crate::live_tuning::read_optional(path).map_err(|err| {
            crate::live_tuning::tune_err("tune_io", err, "check that the directory is readable")
        })?,
        None => None,
    };
    if let Some(path) = path {
        crate::live_tuning::write_bytes(path, &after_bytes)
            .map_err(|err| crate::live_tuning::tune_err("tune_io", err, "check that the path is writable"))?;
    }
    let mut commands = extra;
    commands.push(Box::new(StorePins { before, after }));
    if let Some(path) = path
        && before_bytes.as_deref() != Some(after_bytes.as_slice())
    {
        commands.push(Box::new(crate::live_tuning::RewriteTuneFile {
            path: path.to_path_buf(),
            before: before_bytes,
            after: after_bytes,
        }));
    }
    push_group(world, label, commands);
    Ok(())
}

fn capture_one(world: &World, pin: &PinDial, value: f64) -> Result<Option<Box<dyn EditorCommand>>, RpcError> {
    let current = read_live(world, pin)?;
    if current == value {
        return Ok(None);
    }
    let command: Box<dyn EditorCommand> = match pin.target {
        PinTarget::Field => Box::new(capture_field(world, pin, value)?),
        PinTarget::Lua => Box::new(capture_lua(world, pin, value)?),
        PinTarget::Setting => Box::new(capture_setting(world, pin, value)?),
    };
    Ok(Some(command))
}

/// Creates a pin, or returns the id already bound to the same target.
fn pin_input(world: &mut World, input: PinInput) -> Result<Value, RpcError> {
    plain_text(&input.label, "label")?;
    plain_text(&input.unit, "unit")?;
    plain_text(&input.guid, "guid")?;
    plain_text(&input.component, "component")?;
    plain_text(&input.path, "path")?;
    if input.label.len() > MAX_LABEL_LEN || input.unit.len() > MAX_LABEL_LEN {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "label and unit are at most 64 bytes",
            "shorten the label or unit",
        ));
    }
    if matches!(input.target, PinTarget::Field | PinTarget::Lua) && input.guid.is_empty() {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "guid is required for a field or script pin",
            "pass the entity guid",
        ));
    }
    if input.path.is_empty() {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "path is required",
            "pass the field, property, or settings path",
        ));
    }
    let probe = PinDial {
        id: String::new(),
        label: input.label.clone(),
        widget: PinWidget::Slider,
        target: input.target,
        guid: input.guid.clone(),
        component: input.component.clone(),
        path: input.path.clone(),
        min: 0.0,
        max: 1.0,
        step: 0.0,
        unit: input.unit.clone(),
        ty: input.ty.unwrap_or(PinTy::F32),
        saved: 0.0,
        play: None,
    };
    let (ty, current) = match input.ty {
        Some(ty) => (ty, read_live(world, &probe).unwrap_or(0.0)),
        None => {
            let (ty, number) = typed_current(world, &probe)?;
            (ty, number)
        }
    };
    let widget = widget_for(ty, input.widget)?;
    let raw = input.value.unwrap_or(current);
    let (min, max, step) = range_for(ty, raw, input.min, input.max, input.step);
    let snapped = snap_number(ty, min, max, step, raw)?;
    let key = binding_key(input.target, &input.guid, &input.component, &input.path);
    let seed = input
        .id
        .clone()
        .unwrap_or_else(|| format!("pin.{}.{}", input.component, input.path));
    let existing = world.get_resource::<LivePins>().cloned().unwrap_or_default();
    let id = resolve_id(&existing, input.id.as_deref(), &seed, &key)?;
    if existing.pins.iter().any(|pin| pin.id == id) {
        return Ok(json!({ "id": id, "existing": true }));
    }
    let pin = PinDial {
        id: id.clone(),
        label: input.label,
        widget,
        target: input.target,
        guid: input.guid,
        component: input.component,
        path: input.path,
        min,
        max,
        step,
        unit: input.unit,
        ty,
        saved: snapped,
        play: None,
    };
    let path = match bind_path(world, input.file.as_deref()) {
        Ok(path) => Some(path),
        Err(err) if input.memory_ok && crate::live_tuning::regia_code(&err) == "tune_bad_params" => None,
        Err(err) => return Err(err),
    };
    if path.is_none() {
        return Ok(remember_only(world, pin));
    }
    let before = world.get_resource::<LivePins>().cloned();
    let mut after = before.clone().unwrap_or_default();
    if let Some(path) = &path {
        after.path = Some(path.clone());
    }
    let mut play_wire = None;
    if playing(world) && current != snapped {
        play_wire = Some(wire_of(ty, snapped));
    }
    push_journal(
        &mut after,
        &id,
        &fmt_stored(ty, current),
        &fmt_stored(ty, snapped),
        FROM_PIN,
    );
    let mut stored = pin.clone();
    if play_wire.is_some() {
        stored.play = Some(snapped);
    }
    after.pins.push(stored);
    let mut extra = Vec::new();
    if !playing(world)
        && let Some(command) = capture_one(world, &pin, snapped)?
    {
        extra.push(command);
    }
    commit_pins(world, before, after, extra, path.as_deref(), "Pin live dial")?;
    if let Some(wire) = play_wire {
        queue_play_set(world, &id, &wire);
    }
    let file = path.map(|path| path.display().to_string()).unwrap_or_default();
    Ok(json!({ "id": id, "file": file }))
}

fn typed_current(world: &World, pin: &PinDial) -> Result<(PinTy, f64), RpcError> {
    match pin.target {
        PinTarget::Field => {
            let entity = entity_by_guid(world, &pin.guid).ok_or_else(|| {
                crate::live_tuning::tune_err(
                    "tune_entity_missing",
                    "no entity has that guid",
                    "the entity must be in this world",
                )
            })?;
            let value = crate::command::read_property(world, entity, &pin.component, &pin.path)
                .map_err(command_err)?;
            number_of(value.as_ref())
        }
        PinTarget::Lua => {
            let entity = entity_by_guid(world, &pin.guid).ok_or_else(|| {
                crate::live_tuning::tune_err(
                    "tune_entity_missing",
                    "no entity has that guid",
                    "the entity must be in this world",
                )
            })?;
            let component = world.get::<LuaComponent>(entity).ok_or_else(|| {
                crate::live_tuning::tune_err(
                    "tune_bad_target",
                    "the entity has no script component",
                    "add the script component before pinning it",
                )
            })?;
            match component.props.get(&pin.path) {
                Some(LuaValue::Number(number)) => Ok((PinTy::F64, *number)),
                Some(LuaValue::Bool(bit)) => Ok((PinTy::Bool, if *bit { 1.0 } else { 0.0 })),
                Some(_) => Err(crate::live_tuning::tune_err(
                    "tune_type_mismatch",
                    "that script property is not a number or a bool",
                    "pin a number or bool property",
                )),
                None => Err(crate::live_tuning::tune_err(
                    "tune_bad_target",
                    "the script component has no property of that name",
                    "pass the property name as path",
                )),
            }
        }
        PinTarget::Setting => {
            let settings = world.get_resource::<GameSettings>().ok_or_else(|| {
                crate::live_tuning::tune_err(
                    "tune_bad_target",
                    "game settings are not loaded",
                    "open a project that has settings",
                )
            })?;
            let field = settings.reflect_path(pin.path.as_str()).map_err(|_| {
                crate::live_tuning::tune_err(
                    "tune_bad_target",
                    "that settings path does not exist",
                    "pass a reflect path such as input.sensitivity",
                )
            })?;
            number_of(field)
        }
    }
}

fn wire_of(ty: PinTy, value: f64) -> String {
    if ty == PinTy::Bool {
        if value != 0.0 {
            "bool:true".to_string()
        } else {
            "bool:false".to_string()
        }
    } else {
        format!("num:{}", fmt_num(value))
    }
}

fn queue_play_set(world: &mut World, id: &str, wire: &str) {
    world
        .get_resource_or_insert_with(crate::pie::PieRequests::default)
        .push(crate::pie::PieRequest::SetLivePin {
            id: id.to_owned(),
            value: wire.to_owned(),
        });
}

fn find_pin<'a>(pins: &'a LivePins, id: &str) -> Option<&'a PinDial> {
    pins.pins.iter().find(|pin| pin.id == id)
}

/// The dock owns this id, so a slider edits the pin instead of the game.
#[must_use]
pub(crate) fn owns_pin(world: &World, id: &str) -> bool {
    world
        .get_resource::<LivePins>()
        .is_some_and(|pins| pins.pins.iter().any(|pin| pin.id == id))
}

/// True after a project pin file has been loaded, including before the first draw.
pub(crate) fn has_pins(world: &mut World) -> bool {
    load_if_empty(world);
    world
        .get_resource::<LivePins>()
        .is_some_and(|pins| !pins.pins.is_empty())
}

/// Applies a dock slider or checkbox to a pin.
pub(crate) fn set_from_dock(world: &mut World, id: &str, value: &Value) -> Result<(), RpcError> {
    tune_pin_set(world, &json!({ "id": id, "value": value }))?;
    Ok(())
}

fn shown_number(world: &World, pin: &PinDial) -> f64 {
    if let Some(play) = pin.play {
        return play;
    }
    read_live(world, pin).unwrap_or(pin.saved)
}

fn apply_edit_set(world: &mut World, id: &str, snapped: f64) -> Result<Value, RpcError> {
    let before = world.get_resource::<LivePins>().cloned().ok_or_else(|| {
        crate::live_tuning::tune_err("tune_bad_params", "no pin has that id", "pin the field first")
    })?;
    let pin = find_pin(&before, id).cloned().ok_or_else(|| {
        crate::live_tuning::tune_err("tune_bad_params", "no pin has that id", "pin the field first")
    })?;
    let current = read_live(world, &pin)?;
    if current == snapped {
        return Ok(json!({ "id": id, "value": json_number(&pin, snapped) }));
    }
    let mut after = before.clone();
    push_journal(
        &mut after,
        id,
        &fmt_stored(pin.ty, current),
        &fmt_stored(pin.ty, snapped),
        FROM_EDIT,
    );
    let mut extra = Vec::new();
    if let Some(command) = capture_one(world, &pin, snapped)? {
        extra.push(command);
    }
    let path = after.path.clone();
    commit_pins(world, Some(before), after, extra, path.as_deref(), "Set live pin")?;
    Ok(json!({ "id": id, "value": json_number(&pin, snapped) }))
}

fn apply_play_queue(world: &mut World, id: &str, snapped: f64) -> Result<Value, RpcError> {
    let current = {
        let pins = world.get_resource::<LivePins>().ok_or_else(|| {
            crate::live_tuning::tune_err("tune_bad_params", "no pin has that id", "pin the field first")
        })?;
        let pin = find_pin(pins, id).ok_or_else(|| {
            crate::live_tuning::tune_err("tune_bad_params", "no pin has that id", "pin the field first")
        })?;
        let live = read_live(world, pin).unwrap_or(pin.saved);
        (pin.ty, pin.play.unwrap_or(live), pin.play)
    };
    let (ty, shown, existing) = current;
    if existing == Some(snapped) || (existing.is_none() && shown == snapped) {
        return Ok(json!({ "id": id, "value": json_number_ty(ty, snapped), "queued": false }));
    }
    if let Some(mut pins) = world.get_resource_mut::<LivePins>()
        && let Some(pin) = pins.pins.iter_mut().find(|pin| pin.id == id)
    {
        let old = fmt_stored(ty, shown);
        let new = fmt_stored(ty, snapped);
        pin.play = Some(snapped);
        push_journal(&mut pins, id, &old, &new, FROM_PLAY);
    }
    queue_play_set(world, id, &wire_of(ty, snapped));
    Ok(json!({ "id": id, "queued": true }))
}

fn json_number(pin: &PinDial, value: f64) -> Value {
    json_number_ty(pin.ty, value)
}

fn json_number_ty(ty: PinTy, value: f64) -> Value {
    match ty {
        PinTy::Bool => json!(value != 0.0),
        PinTy::I32 => json!(value.round() as i64),
        PinTy::F32 | PinTy::F64 => json!(value),
    }
}

/// Writes a queued play value onto the play world. The edit baseline stays put.
pub(crate) fn apply_play_set(edit: &World, play: &mut World, id: &str, wire: &str) -> Result<(), RpcError> {
    let pin = edit
        .get_resource::<LivePins>()
        .and_then(|pins| find_pin(pins, id).cloned())
        .ok_or_else(|| {
            crate::live_tuning::tune_err("tune_bad_params", "no pin has that id", "pin the field first")
        })?;
    let value = parse_wire(pin.ty, wire)?;
    let snapped = snap_number(pin.ty, pin.min, pin.max, pin.step, value)?;
    write_play(play, &pin, snapped)
}

fn parse_wire(ty: PinTy, wire: &str) -> Result<f64, RpcError> {
    if let Some(rest) = wire.strip_prefix("bool:") {
        if ty != PinTy::Bool {
            return Err(crate::live_tuning::tune_err(
                "tune_type_mismatch",
                "a number pin cannot take a bool",
                "pass num:<value>",
            ));
        }
        return match rest {
            "true" => Ok(1.0),
            "false" => Ok(0.0),
            _ => Err(crate::live_tuning::tune_err(
                "tune_bad_params",
                "bool wire is bool:true or bool:false",
                "pass one of those two",
            )),
        };
    }
    if let Some(rest) = wire.strip_prefix("num:") {
        if ty == PinTy::Bool {
            return Err(crate::live_tuning::tune_err(
                "tune_type_mismatch",
                "a bool pin cannot take a number",
                "pass bool:true or bool:false",
            ));
        }
        let number: f64 = rest.parse().map_err(|_| {
            crate::live_tuning::tune_err("tune_bad_params", "num wire is not a number", "pass num:<value>")
        })?;
        if !number.is_finite() {
            return Err(crate::live_tuning::tune_err(
                "tune_out_of_range",
                "the value is not finite",
                "pass a finite number",
            ));
        }
        return Ok(number);
    }
    Err(crate::live_tuning::tune_err(
        "tune_bad_params",
        "the play value must start with bool: or num:",
        "queue bool:true, bool:false, or num:<value>",
    ))
}

fn write_play(play: &mut World, pin: &PinDial, value: f64) -> Result<(), RpcError> {
    match pin.target {
        PinTarget::Field => {
            let mut command = capture_field(play, pin, value)?;
            command.apply(play);
            Ok(())
        }
        PinTarget::Lua => write_play_lua(play, pin, value),
        PinTarget::Setting => {
            let mut settings = play.get_resource::<GameSettings>().cloned().ok_or_else(|| {
                crate::live_tuning::tune_err(
                    "tune_bad_target",
                    "game settings are not loaded",
                    "the play world has no settings",
                )
            })?;
            write_setting(&mut settings, &pin.path, pin.ty, value)?;
            play.insert_resource(settings);
            Ok(())
        }
    }
}

fn write_play_lua(play: &mut World, pin: &PinDial, value: f64) -> Result<(), RpcError> {
    let entity = entity_by_guid(play, &pin.guid).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_entity_missing",
            "no entity has that guid",
            "the play world has no such entity",
        )
    })?;
    let mut component = play.get_mut::<LuaComponent>(entity).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_bad_target",
            "the entity has no script component",
            "the play world is missing that component",
        )
    })?;
    if component.decl != pin.component {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_target",
            "the script component name does not match",
            "the play component declaration differs",
        ));
    }
    component
        .props
        .insert(pin.path.clone(), lua_stored(pin.ty, value));
    Ok(())
}

/// Pins whose play component differs from the edit component, plus a tuned session.
#[must_use]
pub(crate) fn change_count(edit: &World, play: &World) -> usize {
    let pins = edit
        .get_resource::<LivePins>()
        .map(|pins| pins.pins.clone())
        .unwrap_or_default();
    let mut count = 0;
    for pin in &pins {
        if let (Ok(left), Ok(right)) = (read_live(edit, pin), read_live(play, pin))
            && left != right
        {
            count += 1;
        }
    }
    if play
        .get_resource::<regia_agent::tune::TuneSession>()
        .is_some_and(|session| session.0.is_tuned())
    {
        count += 1;
    }
    count
}

/// Drops play-world dots. The components stay as they are.
pub(crate) fn clear_play_overrides(world: &mut World) {
    if let Some(mut pins) = world.get_resource_mut::<LivePins>() {
        for pin in &mut pins.pins {
            pin.play = None;
        }
    }
}

/// A restart or a panic stop discards an open offer and any play dots.
pub(crate) fn abandon_play_tuning(world: &mut World) {
    world.remove_resource::<TuneStopOffer>();
    clear_play_overrides(world);
}

/// Opens the dock and says how many changes Stop is holding.
pub(crate) fn open_offer(world: &mut World, changed: usize) {
    crate::live_tuning::note_and_open(world, offer_message(changed));
    crate::editor_layout::LayoutRequests::push(
        world,
        crate::editor_layout::LayoutRequest::Open(crate::shell::Panel::LiveTuning),
    );
}

/// The sentence the dock shows while Stop is waiting.
#[must_use]
pub(crate) fn offer_message(changed: usize) -> String {
    tr!(
        "ed-tune-pins-stop-offer",
        "{ $count ->\n    [one] { $count } tuning change. Keep it, or stop again to discard.\n   *[other] { $count } tuning changes. Keep them, or stop again to discard.\n}",
        count = changed
    )
}

/// Queues a keep. The editor loop applies it on the play world.
pub(crate) fn request_keep(world: &mut World, file: Option<String>) -> String {
    if !playing(world) {
        return "play is not running".to_string();
    }
    world
        .get_resource_or_insert_with(crate::pie::PieRequests::default)
        .push(crate::pie::PieRequest::KeepLiveTuning { file });
    "keep queued".to_string()
}

/// Copies differing pins onto the edit world and writes a session patch when the game is tuned.
///
/// `Ok(0)` means nothing differed: the caller leaves play running. A tuned session with no pin
/// diffs still counts as one and writes the patch. `file` is that patch path, not the pin file.
pub(crate) fn keep_play_changes(
    edit: &mut World,
    play: &World,
    file: Option<&str>,
) -> Result<usize, RpcError> {
    let pins = edit
        .get_resource::<LivePins>()
        .map(|pins| pins.pins.clone())
        .unwrap_or_default();
    let mut diffs = Vec::new();
    for pin in pins {
        match (read_live(edit, &pin), read_live(play, &pin)) {
            (Ok(left), Ok(right)) if left != right => diffs.push((pin, left, right)),
            _ => {}
        }
    }
    let tuned = play
        .get_resource::<regia_agent::tune::TuneSession>()
        .filter(|session| session.0.is_tuned())
        .map(|session| session.0.export_patch().map_err(crate::live_tuning::tune_from));
    let patch = match tuned {
        Some(result) => Some(result?),
        None => None,
    };
    if diffs.is_empty() && patch.is_none() {
        return Ok(0);
    }
    let commands = plan_keep(edit, &diffs)?;
    if let Some(text) = &patch {
        write_kept_patch(edit, file, text)?;
    }
    let count = diffs.len() + usize::from(patch.is_some());
    if !commands.is_empty() {
        push_group(edit, "Keep tuning", commands);
    }
    clear_play_overrides(edit);
    if let Some(mut pins) = edit.get_resource_mut::<LivePins>() {
        for (pin, old, new) in &diffs {
            push_journal(
                &mut pins,
                &pin.id,
                &fmt_stored(pin.ty, *old),
                &fmt_stored(pin.ty, *new),
                FROM_KEEP,
            );
        }
        if patch.is_some() {
            push_journal(&mut pins, "session", "shipped", "patch", FROM_KEEP);
        }
    }
    Ok(count)
}

fn plan_keep(edit: &World, diffs: &[(PinDial, f64, f64)]) -> Result<Vec<Box<dyn EditorCommand>>, RpcError> {
    let mut commands: Vec<Box<dyn EditorCommand>> = Vec::new();
    let mut lua: BTreeMap<(String, String), (Entity, LuaComponent)> = BTreeMap::new();
    let mut settings = edit.get_resource::<GameSettings>().cloned();
    let mut settings_used = false;
    for (pin, _old, new) in diffs {
        match pin.target {
            PinTarget::Field => commands.push(Box::new(capture_field(edit, pin, *new)?)),
            PinTarget::Lua => stage_lua(edit, &mut lua, pin, *new)?,
            PinTarget::Setting => {
                let settings = settings.as_mut().ok_or_else(|| {
                    crate::live_tuning::tune_err(
                        "tune_bad_target",
                        "game settings are not loaded",
                        "open a project that has settings",
                    )
                })?;
                write_setting(settings, &pin.path, pin.ty, *new)?;
                settings_used = true;
            }
        }
    }
    for ((_, _), (entity, next)) in lua {
        let command = SetProperty::capture(edit, entity, crate::lua_inspector::TYPE_PATH, "", Box::new(next))
            .map_err(command_err)?;
        commands.push(Box::new(command));
    }
    if settings_used && let Some(new) = settings {
        let old = edit.get_resource::<GameSettings>().cloned().ok_or_else(|| {
            crate::live_tuning::tune_err(
                "tune_bad_target",
                "game settings are not loaded",
                "open a project that has settings",
            )
        })?;
        commands.push(Box::new(ReplaceSettings { old, new }));
    }
    Ok(commands)
}

fn stage_lua(
    edit: &World,
    lua: &mut BTreeMap<(String, String), (Entity, LuaComponent)>,
    pin: &PinDial,
    value: f64,
) -> Result<(), RpcError> {
    let key = (pin.guid.clone(), pin.component.clone());
    if !lua.contains_key(&key) {
        let entity = entity_by_guid(edit, &pin.guid).ok_or_else(|| {
            crate::live_tuning::tune_err(
                "tune_entity_missing",
                "no entity has that guid",
                "the edit world is missing that entity",
            )
        })?;
        let component = edit.get::<LuaComponent>(entity).cloned().ok_or_else(|| {
            crate::live_tuning::tune_err(
                "tune_bad_target",
                "the entity has no script component",
                "add the script component before keeping it",
            )
        })?;
        lua.insert(key.clone(), (entity, component));
    }
    let slot = lua.get_mut(&key).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_bad_target",
            "the script component could not be staged",
            "pin the property again",
        )
    })?;
    slot.1.props.insert(pin.path.clone(), lua_stored(pin.ty, value));
    Ok(())
}

fn write_kept_patch(edit: &mut World, file: Option<&str>, text: &str) -> Result<(), RpcError> {
    let path = if let Some(file) = file {
        crate::live_tuning::check_tune_path(file)?;
        Some(PathBuf::from(file))
    } else {
        project_root(edit).map(|root| root.join("config").join("kept_session.tune.ron"))
    };
    if let Some(path) = &path {
        crate::live_tuning::write_bytes(path, text.as_bytes()).map_err(|err| {
            crate::live_tuning::tune_err("tune_io", err, "check that the patch path is writable")
        })?;
    }
    edit.insert_resource(KeptTunePatch {
        text: text.to_owned(),
        path,
    });
    Ok(())
}

fn delta_text(ty: PinTy, saved: f64, shown: f64) -> String {
    if shown == saved {
        return String::new();
    }
    if ty == PinTy::Bool {
        return "changed".to_string();
    }
    let delta = shown - saved;
    if delta > 0.0 {
        format!("+{}", fmt_num(delta))
    } else {
        fmt_num(delta)
    }
}

fn dial_json(pin: &PinDial, shown: f64) -> Value {
    let kind = match pin.ty {
        PinTy::Bool => "bool",
        PinTy::I32 => "i32",
        PinTy::F32 | PinTy::F64 => "f32",
    };
    let (hint_low, hint_high) = if pin.ty == PinTy::Bool {
        ("off".to_string(), "on".to_string())
    } else {
        (fmt_num(pin.min), fmt_num(pin.max))
    };
    json!({
        "id": pin.id,
        "group": PIN_GROUP,
        "kind": kind,
        "label": pin.label,
        "unit": pin.unit,
        "min": pin.min,
        "max": pin.max,
        "step": pin.step,
        "hint_low": hint_low,
        "hint_high": hint_high,
        "value": json_number(pin, shown),
        "shipped": json_number(pin, pin.saved),
        "delta_text": delta_text(pin.ty, pin.saved, shown),
        "pin": true,
        "play": pin.play.is_some(),
    })
}

/// Adds pin rows to a `tune.list` shaped object. The caller reorders groups afterwards.
pub(crate) fn merge_into_list(world: &mut World, list: &mut Value) {
    load_if_empty(world);
    let pins = world
        .get_resource::<LivePins>()
        .map(|pins| pins.pins.clone())
        .unwrap_or_default();
    if pins.is_empty() {
        return;
    }
    let mut rows = Vec::new();
    let mut changed = 0u64;
    for pin in &pins {
        let shown = shown_number(world, pin);
        if shown != pin.saved {
            changed += 1;
        }
        rows.push(dial_json(pin, shown));
    }
    if !list.get("dials").and_then(Value::as_array).is_some() {
        list["dials"] = json!([]);
    }
    if let Some(dials) = list.get_mut("dials").and_then(Value::as_array_mut) {
        dials.extend(rows);
    }
    if !list.get("groups").and_then(Value::as_array).is_some() {
        list["groups"] = json!([]);
    }
    if let Some(groups) = list.get_mut("groups").and_then(Value::as_array_mut) {
        if let Some(group) = groups
            .iter_mut()
            .find(|group| group.get("name").and_then(Value::as_str) == Some(PIN_GROUP))
        {
            group["changed"] = json!(changed);
        } else {
            groups.push(json!({ "name": PIN_GROUP, "changed": changed }));
        }
    }
    let base = list.get("changed").and_then(Value::as_u64).unwrap_or(0);
    list["changed"] = json!(base + changed);
}

/// Local journal lines, oldest first.
#[must_use]
pub(crate) fn journal_lines(world: &World) -> Vec<String> {
    world
        .get_resource::<LivePins>()
        .map(|pins| {
            pins.journal
                .iter()
                .map(|entry| {
                    format!(
                        "step {}: {} {} -> {} from {}",
                        entry.step, entry.id, entry.old, entry.new, entry.from
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Pins each reflect path the inspector menu collected. A bad field is logged and skipped.
pub(crate) fn pin_inspector_fields(world: &mut World, entity: Entity, component: &str, paths: &[String]) {
    for path in paths {
        if let Err(err) = pin_one_field(world, entity, component, path) {
            tracing::warn!(target: "regia_editor", "live pin: {}", err.message);
        }
    }
}

fn pin_one_field(world: &mut World, entity: Entity, component: &str, path: &str) -> Result<Value, RpcError> {
    let guid = guid_text(world, entity).ok_or_else(|| {
        crate::live_tuning::tune_err(
            "tune_entity_missing",
            "the entity has no guid",
            "pin an entity that has a guid",
        )
    })?;
    pin_input(
        world,
        PinInput {
            id: None,
            label: fit_label(path),
            target: PinTarget::Field,
            widget: None,
            guid,
            component: component.to_owned(),
            path: path.to_owned(),
            min: None,
            max: None,
            step: None,
            unit: String::new(),
            value: None,
            ty: None,
            file: None,
            memory_ok: true,
        },
    )
}

/// Pins script properties from the Lua inspector menu.
pub(crate) fn pin_lua_properties(world: &mut World, entity: Entity, decl: &str, props: &[String]) {
    let Some(guid) = guid_text(world, entity) else {
        tracing::warn!(target: "regia_editor", "live pin: the entity has no guid");
        return;
    };
    for prop in props {
        let result = pin_input(
            world,
            PinInput {
                id: None,
                label: fit_label(prop),
                target: PinTarget::Lua,
                widget: None,
                guid: guid.clone(),
                component: decl.to_owned(),
                path: prop.clone(),
                min: None,
                max: None,
                step: None,
                unit: String::new(),
                value: None,
                ty: None,
                file: None,
                memory_ok: true,
            },
        );
        if let Err(err) = result {
            tracing::warn!(target: "regia_editor", "live pin: {}", err.message);
        }
    }
}

fn opt_text<'a>(params: &'a Value, name: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(RpcError::wrong_type(name, "a string")),
    }
}

fn req_text<'a>(params: &'a Value, name: &str) -> Result<&'a str, RpcError> {
    opt_text(params, name)?
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            crate::live_tuning::tune_err(
                "tune_bad_params",
                format!("{name} is required"),
                format!("pass {name}"),
            )
        })
}

fn opt_f64(params: &Value, name: &str) -> Result<Option<f64>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or_else(|| {
                crate::live_tuning::tune_err(
                    "tune_bad_params",
                    format!("{name} must be a finite number"),
                    "pass a finite number",
                )
            }),
        Some(_) => Err(RpcError::wrong_type(name, "a number")),
    }
}

fn parse_target(text: &str) -> Result<PinTarget, RpcError> {
    match text {
        "field" => Ok(PinTarget::Field),
        "lua" => Ok(PinTarget::Lua),
        "setting" => Ok(PinTarget::Setting),
        _ => Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "target is field, lua, or setting",
            "pass one of those three",
        )),
    }
}

fn parse_widget(text: &str) -> Result<PinWidget, RpcError> {
    match text {
        "slider" => Ok(PinWidget::Slider),
        "toggle" => Ok(PinWidget::Toggle),
        _ => Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "widget is slider or toggle",
            "pass slider or toggle",
        )),
    }
}

fn value_number(ty: PinTy, value: &Value) -> Result<f64, RpcError> {
    match (ty, value) {
        (PinTy::Bool, Value::Bool(true)) => Ok(1.0),
        (PinTy::Bool, Value::Bool(false)) => Ok(0.0),
        (PinTy::Bool, _) => Err(crate::live_tuning::tune_err(
            "tune_type_mismatch",
            "a bool pin takes true or false",
            "pass a boolean",
        )),
        (_, Value::Number(number)) => number.as_f64().filter(|value| value.is_finite()).ok_or_else(|| {
            crate::live_tuning::tune_err(
                "tune_out_of_range",
                "the value is not a finite number",
                "pass a finite number",
            )
        }),
        _ => Err(crate::live_tuning::tune_err(
            "tune_type_mismatch",
            "a number pin takes a JSON number",
            "pass a number",
        )),
    }
}

fn tune_pin(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = req_text(params, "id")?;
    let label = req_text(params, "label")?;
    let target = parse_target(req_text(params, "target")?)?;
    let widget = parse_widget(req_text(params, "widget")?)?;
    let guid = opt_text(params, "guid")?.unwrap_or("").to_owned();
    let component = opt_text(params, "component")?.unwrap_or("").to_owned();
    let path = opt_text(params, "path")?.unwrap_or("").to_owned();
    if matches!(target, PinTarget::Field | PinTarget::Lua) && (guid.is_empty() || component.is_empty()) {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "guid and component are required for a field or script pin",
            "pass both",
        ));
    }
    let value = match params.get("value") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.clone()),
    };
    let ty = if widget == PinWidget::Toggle {
        Some(PinTy::Bool)
    } else {
        None
    };
    let number = match (&value, ty) {
        (Some(value), Some(PinTy::Bool)) => Some(value_number(PinTy::Bool, value)?),
        (Some(value), None) => Some(value_number(PinTy::F32, value)?),
        _ => None,
    };
    pin_input(
        world,
        PinInput {
            id: Some(id.to_owned()),
            label: label.to_owned(),
            target,
            widget: Some(widget),
            guid,
            component,
            path,
            min: opt_f64(params, "min")?,
            max: opt_f64(params, "max")?,
            step: opt_f64(params, "step")?,
            unit: opt_text(params, "unit")?.unwrap_or("").to_owned(),
            value: number,
            ty,
            file: opt_text(params, "file")?.map(str::to_owned),
            memory_ok: false,
        },
    )
}

fn tune_unpin(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = req_text(params, "id")?;
    let path = bind_path(world, opt_text(params, "file")?)?;
    let before = world.get_resource::<LivePins>().cloned().ok_or_else(|| {
        crate::live_tuning::tune_err("tune_bad_params", "no pin has that id", "pin the field first")
    })?;
    if !before.pins.iter().any(|pin| pin.id == id) {
        return Err(crate::live_tuning::tune_err(
            "tune_bad_params",
            "no pin has that id",
            "pin the field first",
        ));
    }
    let mut after = before.clone();
    after.path = Some(path.clone());
    after.pins.retain(|pin| pin.id != id);
    push_journal(&mut after, id, "", "", FROM_UNPIN);
    commit_pins(
        world,
        Some(before),
        after,
        Vec::new(),
        Some(&path),
        "Unpin live dial",
    )?;
    Ok(json!({ "id": id, "removed": true }))
}

fn tune_pins(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(file) = opt_text(params, "file")? {
        let _ = bind_path(world, Some(file))?;
    } else {
        load_if_empty(world);
    }
    let pins = world.get_resource::<LivePins>().cloned().unwrap_or_default();
    let rows: Vec<Value> = pins
        .pins
        .iter()
        .map(|pin| {
            json!({
                "id": pin.id,
                "label": pin.label,
                "target": match pin.target {
                    PinTarget::Field => "field",
                    PinTarget::Lua => "lua",
                    PinTarget::Setting => "setting",
                },
                "guid": pin.guid,
                "component": pin.component,
                "path": pin.path,
                "value": json_number(pin, shown_number(world, pin)),
                "saved": json_number(pin, pin.saved),
            })
        })
        .collect();
    let journal: Vec<Value> = pins
        .journal
        .iter()
        .map(|entry| {
            json!({
                "step": entry.step,
                "id": entry.id,
                "old": entry.old,
                "new": entry.new,
                "from": entry.from,
            })
        })
        .collect();
    Ok(json!({
        "file": pins.path.map(|path| path.display().to_string()).unwrap_or_default(),
        "pins": rows,
        "journal": journal,
    }))
}

fn tune_pin_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let id = req_text(params, "id")?;
    let value = params.get("value").ok_or_else(|| {
        crate::live_tuning::tune_err("tune_bad_params", "value is required", "pass a number or a bool")
    })?;
    if let Some(file) = opt_text(params, "file")? {
        let _ = bind_path(world, Some(file))?;
    }
    let pin = world
        .get_resource::<LivePins>()
        .and_then(|pins| find_pin(pins, id).cloned())
        .ok_or_else(|| {
            crate::live_tuning::tune_err("tune_bad_params", "no pin has that id", "pin the field first")
        })?;
    let number = value_number(pin.ty, value)?;
    let snapped = snap_number(pin.ty, pin.min, pin.max, pin.step, number)?;
    if playing(world) {
        apply_play_queue(world, id, snapped)
    } else {
        apply_edit_set(world, id, snapped)
    }
}

fn tune_pin_keep(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let file = opt_text(params, "file")?.map(str::to_owned);
    if let Some(file) = &file {
        crate::live_tuning::check_tune_path(file)?;
    }
    if !playing(world) {
        return Err(crate::live_tuning::tune_err(
            "tune_not_playing",
            "play is not running",
            "start play before keeping",
        ));
    }
    world
        .get_resource_or_insert_with(crate::pie::PieRequests::default)
        .push(crate::pie::PieRequest::KeepLiveTuning { file });
    Ok(json!({ "queued": true }))
}

/// Editor agent methods for pins and the stop-play keep.
#[must_use]
pub(crate) fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.tune_pin",
                tool: "tune_pin",
                description: "Pin a reflected field, a Lua property, or a setting into the Live Tuning dock. \
                    The pin is a user preset in an editor-owned .tune.ron. The same target returns the existing id. \
                    Errors: tune_bad_params, tune_bad_target, tune_type_mismatch, tune_entity_missing, \
                    tune_format, tune_out_of_range, tune_io.",
                params: &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: true,
                        description: "Pin id. 1 to 64 bytes of letters, digits, '_' and '.'.",
                    },
                    ParamSchema {
                        name: "label",
                        kind: "string",
                        required: true,
                        description: "Row label. At most 64 bytes.",
                    },
                    ParamSchema {
                        name: "target",
                        kind: "string",
                        required: true,
                        description: "field, lua, or setting.",
                    },
                    ParamSchema {
                        name: "widget",
                        kind: "string",
                        required: true,
                        description: "slider for a number, toggle for a bool.",
                    },
                    ParamSchema {
                        name: "guid",
                        kind: "string",
                        required: false,
                        description: "Entity guid. Required for field and lua.",
                    },
                    ParamSchema {
                        name: "component",
                        kind: "string",
                        required: false,
                        description: "Component type or script declaration. Required for field and lua.",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: false,
                        description: "Reflect path, script property, or settings path.",
                    },
                    ParamSchema {
                        name: "min",
                        kind: "number",
                        required: false,
                        description: "Slider minimum. Default is min(0, value).",
                    },
                    ParamSchema {
                        name: "max",
                        kind: "number",
                        required: false,
                        description: "Slider maximum. Default is max(1, value).",
                    },
                    ParamSchema {
                        name: "step",
                        kind: "number",
                        required: false,
                        description: "Snap step. 0 means no snap.",
                    },
                    ParamSchema {
                        name: "unit",
                        kind: "string",
                        required: false,
                        description: "Unit drawn after the value.",
                    },
                    ParamSchema {
                        name: "value",
                        kind: "any",
                        required: false,
                        description: "Value to store. Omit to keep the current value.",
                    },
                    ParamSchema {
                        name: "file",
                        kind: "string",
                        required: false,
                        description: "Editor .tune.ron that stores the pins. Default config/live_pins.tune.ron.",
                    },
                ],
                result: "{ id, file } or { id, existing: true }",
                mutating: true,
                permission: Permission::Play,
            },
            tune_pin as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_pin_keep",
                tool: "tune_pin_keep",
                description: "Queue a copy of play-world pin changes onto the edit world. file is the session \
                    patch path when the game dials are tuned, not the pin file. Nothing is written until the \
                    editor loop applies the queue. Errors: tune_not_playing, tune_bad_params, tune_nothing_to_keep.",
                params: &[ParamSchema {
                    name: "file",
                    kind: "string",
                    required: false,
                    description: "Patch path ending in .tune.ron. Default config/kept_session.tune.ron.",
                }],
                result: "{ queued: true }",
                mutating: true,
                permission: Permission::Play,
            },
            tune_pin_keep as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_pin_set",
                tool: "tune_pin_set",
                description: "Set a pin. In edit mode the write is one undo step and the saved baseline stays. \
                    In play the edit world is unchanged and the value is queued onto the play world. \
                    Errors: tune_bad_params, tune_type_mismatch, tune_out_of_range, tune_entity_missing, tune_io.",
                params: &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: true,
                        description: "Pin id from editor.tune_pins.",
                    },
                    ParamSchema {
                        name: "value",
                        kind: "any",
                        required: true,
                        description: "A JSON number, or true or false for a toggle.",
                    },
                    ParamSchema {
                        name: "file",
                        kind: "string",
                        required: false,
                        description: "Pin file, when it is not already open.",
                    },
                ],
                result: "{ id, value } or { id, queued: true }",
                mutating: true,
                permission: Permission::Play,
            },
            tune_pin_set as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_pins",
                tool: "tune_pins",
                description: "List editor pins and the local journal. Errors: tune_bad_params, tune_format, tune_io.",
                params: &[ParamSchema {
                    name: "file",
                    kind: "string",
                    required: false,
                    description: "Pin file to read. Default config/live_pins.tune.ron under the open project.",
                }],
                result: "{ file, pins, journal }",
                mutating: false,
                permission: Permission::Read,
            },
            tune_pins as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tune_unpin",
                tool: "tune_unpin",
                description: "Remove a pin and rewrite the pin file. The component value stays. \
                    Errors: tune_bad_params, tune_format, tune_io.",
                params: &[
                    ParamSchema {
                        name: "id",
                        kind: "string",
                        required: true,
                        description: "Pin id to remove.",
                    },
                    ParamSchema {
                        name: "file",
                        kind: "string",
                        required: false,
                        description: "Pin file, when it is not already open.",
                    },
                ],
                result: "{ id, removed: true }",
                mutating: true,
                permission: Permission::Play,
            },
            tune_unpin as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_app::prelude::App;
    use regia_core::id::Guid;
    use regia_core::math::Vec3;
    use regia_scene::prelude::{EntityGuid, Transform};

    fn app_dir(label: &str) -> (App, std::path::PathBuf) {
        let dir = regia_test_utils::unique_temp_dir(label);
        let mut app = App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.world_mut().insert_resource(crate::agent_ext::EditorProject {
            root: Some(dir.clone()),
        });
        app.insert_resource(crate::command::UndoStack::new());
        (app, dir)
    }

    #[test]
    fn stop_decision_keeps_nothing_until_the_offer_is_open() {
        assert_eq!(stop_decision(false, 0), StopDecision::Stop);
        assert_eq!(stop_decision(false, 2), StopDecision::Offer);
        assert_eq!(stop_decision(true, 2), StopDecision::Discard);
        assert_eq!(stop_decision(true, 0), StopDecision::Discard);
    }

    #[test]
    fn a_pin_round_trips_through_the_tune_file_and_keeps_other_presets() {
        let mut dials = BTreeMap::new();
        dials.insert("hover.lift".to_string(), FileValue::Int(3));
        let other = TuneFilePreset {
            name: "morning".to_string(),
            kind: FilePresetKind::Game,
            note: "a game preset".to_string(),
            values: BTreeMap::from([("hover.lift".to_string(), FileValue::Int(3))]),
        };
        let pin = PinDial {
            id: "lift".to_string(),
            label: "Lift".to_string(),
            widget: PinWidget::Slider,
            target: PinTarget::Field,
            guid: "11111111-1111-1111-1111-111111111111".to_string(),
            component: "Transform".to_string(),
            path: "translation.x".to_string(),
            min: 0.0,
            max: 10.0,
            step: 0.0,
            unit: "m".to_string(),
            ty: PinTy::F32,
            saved: 4.0,
            play: None,
        };
        let pins = LivePins {
            pins: vec![pin],
            other: vec![other],
            dials,
            ..LivePins::default()
        };
        let text = canonical_text(&pins).expect("canonical");
        assert!(!text.contains("10.0"), "{text}");
        let parsed = parse_tune(&text).expect("parse");
        assert_eq!(parsed.dials.get("hover.lift"), Some(&FileValue::Int(3)));
        let (loaded, other) = split_file(&parsed).expect("split");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].id, "lift");
        assert_eq!(loaded[0].saved, 4.0);
        assert_eq!(loaded[0].path, "translation.x");
        assert_eq!(other.len(), 1);
        assert_eq!(other[0].name, "morning");
        let bad = TuneFile {
            dials: BTreeMap::new(),
            presets: vec![TuneFilePreset {
                name: "bad".to_string(),
                kind: FilePresetKind::User,
                note: "slider\t".to_string(),
                values: BTreeMap::new(),
            }],
        };
        let err = split_file(&bad).expect_err("short note");
        assert_eq!(crate::live_tuning::regia_code(&err), "tune_format");
    }

    #[test]
    fn pinning_a_field_is_one_undo_and_rewrites_the_pin_file() {
        let (mut app, dir) = app_dir("tune-pin-field");
        let guid = Guid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111);
        let entity = app
            .world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
                EntityGuid(guid),
            ))
            .id();
        let created = tune_pin(
            app.world_mut(),
            &json!({
                "id": "lift",
                "label": "Lift",
                "target": "field",
                "widget": "slider",
                "guid": guid.to_string(),
                "component": "Transform",
                "path": "translation.x",
                "min": 0,
                "max": 10,
                "value": 4.0,
            }),
        )
        .expect("pin");
        assert_eq!(created["id"], "lift");
        assert_eq!(
            app.world()
                .get::<Transform>(entity)
                .expect("transform")
                .translation
                .x,
            4.0
        );
        let path = dir.join("config").join("live_pins.tune.ron");
        let text = std::fs::read_to_string(&path).expect("file");
        assert!(!text.contains("10.0"), "{text}");
        let parsed = parse_tune(&text).expect("parse");
        assert!(parsed.dials.is_empty());
        assert_eq!(parsed.presets.len(), 1);
        assert_eq!(parsed.presets[0].kind, FilePresetKind::User);
        assert_eq!(parsed.presets[0].values.get("v"), Some(&FileValue::Int(4)));
        assert!(crate::command::undo_world(app.world_mut()));
        assert_eq!(
            app.world()
                .get::<Transform>(entity)
                .expect("transform")
                .translation
                .x,
            1.0
        );
        assert!(app.world().get_resource::<LivePins>().is_none());
        assert!(!path.exists());
    }

    #[test]
    fn a_vec3_path_is_a_type_mismatch_and_keep_needs_play() {
        let (mut app, _dir) = app_dir("tune-pin-mismatch");
        let guid = Guid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222);
        app.world_mut().spawn((
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
            EntityGuid(guid),
        ));
        let err = tune_pin(
            app.world_mut(),
            &json!({
                "id": "whole",
                "label": "Whole",
                "target": "field",
                "widget": "slider",
                "guid": guid.to_string(),
                "component": "Transform",
                "path": "translation",
                "value": 1.0,
            }),
        )
        .expect_err("vec3");
        assert_eq!(crate::live_tuning::regia_code(&err), "tune_type_mismatch");
        let err = tune_pin_keep(app.world_mut(), &json!({})).expect_err("stopped");
        assert_eq!(crate::live_tuning::regia_code(&err), "tune_not_playing");
    }

    #[test]
    fn lua_and_settings_pins_undo() {
        let (mut app, _dir) = app_dir("tune-pin-lua");
        {
            let registry = app.world().resource::<AppTypeRegistry>().clone();
            let mut registry = registry.write();
            registry.register::<LuaComponent>();
            registry.register::<LuaValue>();
        }
        let guid = Guid::from_u128(0x3333_3333_3333_4333_8333_3333_3333_3333);
        let entity = app
            .world_mut()
            .spawn((
                EntityGuid(guid),
                LuaComponent {
                    decl: "mover".to_string(),
                    props: BTreeMap::from([
                        ("speed".to_string(), LuaValue::Number(1.0)),
                        ("on".to_string(), LuaValue::Bool(false)),
                    ]),
                },
            ))
            .id();
        tune_pin(
            app.world_mut(),
            &json!({
                "id": "speed",
                "label": "Speed",
                "target": "lua",
                "widget": "slider",
                "guid": guid.to_string(),
                "component": "mover",
                "path": "speed",
                "min": 0,
                "max": 5,
                "value": 2.5,
            }),
        )
        .expect("speed");
        let speed = app
            .world()
            .get::<LuaComponent>(entity)
            .expect("lua")
            .props
            .get("speed")
            .cloned();
        assert_eq!(speed, Some(LuaValue::Number(2.5)));
        tune_pin(
            app.world_mut(),
            &json!({
                "id": "armed",
                "label": "Armed",
                "target": "lua",
                "widget": "toggle",
                "guid": guid.to_string(),
                "component": "mover",
                "path": "on",
                "value": true,
            }),
        )
        .expect("bool");
        assert_eq!(
            app.world()
                .get::<LuaComponent>(entity)
                .expect("lua")
                .props
                .get("on"),
            Some(&LuaValue::Bool(true))
        );
        assert!(crate::command::undo_world(app.world_mut()));
        assert_eq!(
            app.world()
                .get::<LuaComponent>(entity)
                .expect("lua")
                .props
                .get("on"),
            Some(&LuaValue::Bool(false))
        );

        app.world_mut().insert_resource(GameSettings::default());
        tune_pin(
            app.world_mut(),
            &json!({
                "id": "sens",
                "label": "Sens",
                "target": "setting",
                "widget": "slider",
                "path": "input.sensitivity",
                "min": 0,
                "max": 5,
                "value": 2.5,
            }),
        )
        .expect("setting");
        assert_eq!(app.world().resource::<GameSettings>().input.sensitivity, 2.5);
        assert!(crate::command::undo_world(app.world_mut()));
        assert_eq!(app.world().resource::<GameSettings>().input.sensitivity, 1.0);
    }

    #[test]
    fn keep_copies_the_play_value_and_a_tuned_session_writes_a_patch() {
        let (mut edit_app, dir) = app_dir("tune-pin-keep");
        let (mut play_app, _) = app_dir("tune-pin-keep-play");
        let guid = Guid::from_u128(0x4444_4444_4444_4444_8444_4444_4444_4444);
        edit_app.world_mut().spawn((
            Transform::from_translation(Vec3::new(1.0, 0.0, 0.0)),
            EntityGuid(guid),
        ));
        play_app.world_mut().spawn((
            Transform::from_translation(Vec3::new(4.0, 0.0, 0.0)),
            EntityGuid(guid),
        ));
        tune_pin(
            edit_app.world_mut(),
            &json!({
                "id": "lift",
                "label": "Lift",
                "target": "field",
                "widget": "slider",
                "guid": guid.to_string(),
                "component": "Transform",
                "path": "translation.x",
                "min": 0,
                "max": 10,
                "value": 1.0,
            }),
        )
        .expect("pin");
        assert_eq!(change_count(edit_app.world(), play_app.world()), 1);
        let kept = keep_play_changes(edit_app.world_mut(), play_app.world(), None).expect("keep");
        assert_eq!(kept, 1);
        let entity = entity_by_guid(edit_app.world(), &guid.to_string()).expect("entity");
        assert_eq!(
            edit_app
                .world()
                .get::<Transform>(entity)
                .expect("transform")
                .translation
                .x,
            4.0
        );

        let mut set = TuneSet::with_live_edit(true);
        set.register_f32(DialSpec::new("a", "AI", DialKind::F32).range(0.0, 10.0), 1.0)
            .expect("register");
        set.set("a", TuneValue::F32(2.0), TuneSource::Editor)
            .expect("set");
        set.apply_pending(0);
        assert!(set.is_tuned());
        play_app
            .world_mut()
            .insert_resource(regia_agent::tune::TuneSession(set));
        assert_eq!(change_count(edit_app.world(), play_app.world()), 1);
        let patch = dir.join("kept.tune.ron");
        let kept = keep_play_changes(
            edit_app.world_mut(),
            play_app.world(),
            Some(patch.to_str().expect("utf8")),
        )
        .expect("patch");
        assert_eq!(kept, 1);
        let text = std::fs::read_to_string(&patch).expect("patch file");
        assert!(text.contains("a"), "{text}");
        clear_play_overrides(edit_app.world_mut());
        assert!(
            edit_app
                .world()
                .resource::<LivePins>()
                .pins
                .iter()
                .all(|pin| pin.play.is_none())
        );
    }

    #[test]
    fn pin_method_names_are_registered() {
        let names: Vec<&str> = methods().into_iter().map(|(schema, _)| schema.name).collect();
        for name in [
            "editor.tune_pin",
            "editor.tune_unpin",
            "editor.tune_pins",
            "editor.tune_pin_set",
            "editor.tune_pin_keep",
        ] {
            assert!(names.contains(&name), "{name}");
        }
    }
}
