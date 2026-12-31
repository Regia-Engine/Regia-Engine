// SPDX-License-Identifier: MPL-2.0
//! Free-form metadata on an entity (ADR-13349): typed key and value entries kept in the
//! `EntityMetadata` component, drawn as the Inspector's last section, saved with the level and read
//! by scripts (Lua `e:metadata(key)`).
//!
//! Every edit (add, change, change type, rename, remove) is one entry on the global undo stack:
//! the first entry adds the component, later ones rewrite its entry list. The agent methods
//! `editor.metadata_list`, `editor.metadata_set` and `editor.metadata_remove` call the same
//! functions as the Inspector rows; `book/agents/inspector.md` documents them and their error codes.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_ecs::reflect::TypePath;
use regia_scene::entity_data::{
    EntityMetadata, METADATA_ENTRIES_MAX, MetadataEntry, MetadataType, MetadataValue, metadata_key_problem,
};
use serde_json::{Value, json};

use crate::data_panels::PanelError;
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/inspector.md";

/// What a metadata edit did.
#[derive(Clone, Debug, PartialEq)]
pub struct MetadataEdit {
    /// The entry's key after the edit.
    pub key: String,
    /// The value the key held before (`None` for a new key).
    pub previous: Option<MetadataValue>,
    /// Whether anything was written (an equal value writes nothing and pushes no undo entry).
    pub changed: bool,
    /// Undo entries after the edit.
    pub undoable: usize,
}

fn component_path() -> &'static str {
    <EntityMetadata as TypePath>::type_path()
}

fn undo_depth(world: &mut World) -> usize {
    world
        .get_resource_or_insert_with(crate::command::UndoStack::new)
        .undo_depth()
}

/// The metadata entries of `entity`, in order (empty when it has none).
#[must_use]
pub fn entries(world: &World, entity: Entity) -> Vec<MetadataEntry> {
    world
        .get::<EntityMetadata>(entity)
        .map(|metadata| metadata.entries.clone())
        .unwrap_or_default()
}

fn check_entity(world: &World, entity: Entity) -> Result<(), PanelError> {
    if world.get_entity(entity).is_err() {
        return Err(PanelError::new(
            "not_found",
            format!("entity {} does not exist", entity.to_bits()),
        ));
    }
    if world.get::<regia_scene::prelude::FeedOwned>(entity).is_some() {
        return Err(PanelError::new(
            "feed_owned",
            "the entity is owned by the DCC feed; bake it to edit it",
        ));
    }
    Ok(())
}

fn check_key(key: &str) -> Result<(), PanelError> {
    match metadata_key_problem(key) {
        Some(problem) => Err(PanelError::new(
            "metadata_key_invalid",
            format!("key {key:?}: {problem}"),
        )),
        None => Ok(()),
    }
}

/// Writes `list` as the entity's entry list: adds the component when the entity has none. One
/// undo entry either way.
fn write_entries(world: &mut World, entity: Entity, list: Vec<MetadataEntry>) -> Result<usize, PanelError> {
    if world.get::<EntityMetadata>(entity).is_some() {
        let report = super::multi::edit_value(world, &[entity], component_path(), "entries", Box::new(list))
            .map_err(|e| PanelError::new(e.code, e.message))?;
        return Ok(report.undo_depth);
    }
    let mut add = crate::command::AddComponent::capture(
        world,
        entity,
        component_path(),
        Box::new(EntityMetadata { entries: list }),
    )
    .map_err(|e| PanelError::new("metadata_unavailable", e.to_string()))?;
    crate::command::EditorCommand::apply_or_unwind(&mut add, world);
    Ok(crate::undo_agent::push_discrete(world, Box::new(add)))
}

/// Sets entry `key` of `entity` to `value`: replaces the value of an existing key (its type may
/// change) or appends a new entry. One undo step; an equal value writes nothing.
///
/// # Errors
///
/// `not_found`, `feed_owned`, `metadata_key_invalid` (empty, longer than 128 bytes, control
/// characters, or leading or trailing spaces), `metadata_value_invalid` (a non-finite number, or
/// text longer than 16 KiB), `metadata_full` (256 entries already), or the edit's own code.
pub fn set(
    world: &mut World,
    entity: Entity,
    key: &str,
    value: MetadataValue,
) -> Result<MetadataEdit, PanelError> {
    check_entity(world, entity)?;
    check_key(key)?;
    if let Some(problem) = value.invalid_reason() {
        return Err(PanelError::new(
            "metadata_value_invalid",
            format!("{key}: {problem}"),
        ));
    }
    let mut metadata = world.get::<EntityMetadata>(entity).cloned().unwrap_or_default();
    let previous = metadata.get(key).cloned();
    if previous.as_ref() == Some(&value) {
        return Ok(MetadataEdit {
            key: key.to_owned(),
            previous,
            changed: false,
            undoable: undo_depth(world),
        });
    }
    if previous.is_none() && metadata.entries.len() >= METADATA_ENTRIES_MAX {
        return Err(PanelError::new(
            "metadata_full",
            format!("an entity holds at most {METADATA_ENTRIES_MAX} metadata entries"),
        ));
    }
    metadata.set(key, value);
    let undoable = write_entries(world, entity, metadata.entries)?;
    Ok(MetadataEdit {
        key: key.to_owned(),
        previous,
        changed: true,
        undoable,
    })
}

/// Adds a new entry `key` holding `value` to `entity`: unlike [`set`], an existing key is refused
/// instead of overwritten. One undo step.
///
/// # Errors
///
/// The codes of [`set`], and `metadata_key_taken` (the entity already has entry `key`).
pub fn add(
    world: &mut World,
    entity: Entity,
    key: &str,
    value: MetadataValue,
) -> Result<MetadataEdit, PanelError> {
    check_entity(world, entity)?;
    if world
        .get::<EntityMetadata>(entity)
        .is_some_and(|metadata| metadata.index_of(key).is_some())
    {
        return Err(PanelError::new(
            "metadata_key_taken",
            format!("the entity already has metadata key {key:?}"),
        ));
    }
    set(world, entity, key, value)
}

/// Removes entry `key` of `entity`. One undo step.
///
/// # Errors
///
/// `not_found`, `feed_owned`, `metadata_missing` (no such key), or the edit's own code.
pub fn remove(world: &mut World, entity: Entity, key: &str) -> Result<MetadataEdit, PanelError> {
    check_entity(world, entity)?;
    let mut metadata = world.get::<EntityMetadata>(entity).cloned().unwrap_or_default();
    let Some(previous) = metadata.remove(key) else {
        return Err(PanelError::new(
            "metadata_missing",
            format!("the entity has no metadata key {key:?}"),
        ));
    };
    let undoable = write_entries(world, entity, metadata.entries)?;
    Ok(MetadataEdit {
        key: key.to_owned(),
        previous: Some(previous),
        changed: true,
        undoable,
    })
}

/// Renames entry `from` of `entity` to `to`, keeping its value and place. One undo step.
///
/// # Errors
///
/// `not_found`, `feed_owned`, `metadata_missing`, `metadata_key_invalid`, `metadata_key_taken`
/// (another entry has key `to`), or the edit's own code.
pub fn rename(world: &mut World, entity: Entity, from: &str, to: &str) -> Result<MetadataEdit, PanelError> {
    check_entity(world, entity)?;
    check_key(to)?;
    let mut metadata = world.get::<EntityMetadata>(entity).cloned().unwrap_or_default();
    let Some(index) = metadata.index_of(from) else {
        return Err(PanelError::new(
            "metadata_missing",
            format!("the entity has no metadata key {from:?}"),
        ));
    };
    let previous = Some(metadata.entries[index].value.clone());
    if from == to {
        return Ok(MetadataEdit {
            key: to.to_owned(),
            previous,
            changed: false,
            undoable: undo_depth(world),
        });
    }
    if metadata.index_of(to).is_some() {
        return Err(PanelError::new(
            "metadata_key_taken",
            format!("the entity already has metadata key {to:?}"),
        ));
    }
    to.clone_into(&mut metadata.entries[index].key);
    let undoable = write_entries(world, entity, metadata.entries)?;
    Ok(MetadataEdit {
        key: to.to_owned(),
        previous,
        changed: true,
        undoable,
    })
}

// ---------------------------------------------------------------------------------------------
// Inspector section
// ---------------------------------------------------------------------------------------------

/// One row action the section asked for this pass.
enum Action {
    /// A new entry from the add row: refused when the key is taken.
    Add(String, MetadataValue),
    Set(String, MetadataValue),
    Rename(String, String),
    Remove(String),
}

/// A value editor whose edit is committed when the gesture ends: a drag released, focus left, or a
/// click or arrow-key step that changed it.
fn finished(response: &egui::Response) -> bool {
    response.drag_stopped()
        || response.lost_focus()
        || (response.changed() && !response.dragged() && !response.has_focus())
}

/// Draws the editor for `value`; returns whether the edit is finished (commit it).
fn value_editor(ui: &mut egui::Ui, value: &mut MetadataValue, key: &str) -> bool {
    let name = tr!("ed-inspector-metadata-value-of", "Value of { $key }", key = key);
    match value {
        MetadataValue::Bool(b) => {
            let response = ui.checkbox(b, "");
            crate::a11y_audit::name(response, egui::WidgetType::Checkbox, &name).changed()
        }
        MetadataValue::Int(i) => {
            let response = ui.add(egui::DragValue::new(i));
            finished(&crate::a11y_audit::name(
                response,
                egui::WidgetType::DragValue,
                &name,
            ))
        }
        MetadataValue::Float(f) => {
            let response = ui.add(egui::DragValue::new(f).speed(0.01));
            finished(&crate::a11y_audit::name(
                response,
                egui::WidgetType::DragValue,
                &name,
            ))
        }
        MetadataValue::Text(s) => {
            let response =
                ui.add(crate::controls::floor_singleline(ui, s).desired_width(ui.spacing().text_edit_width));
            let response = crate::a11y_audit::name(response, egui::WidgetType::TextEdit, &name);
            response.lost_focus()
        }
        MetadataValue::Vec3(v) => {
            let mut done = false;
            for (axis, lane) in [("x", &mut v.x), ("y", &mut v.y), ("z", &mut v.z)] {
                let response = ui.add(egui::DragValue::new(lane).speed(0.01).prefix(format!("{axis} ")));
                let lane_name = tr!(
                    "ed-inspector-metadata-lane-of",
                    "{ $axis } of { $key }",
                    axis = axis,
                    key = key
                );
                done |= finished(&crate::a11y_audit::name(
                    response,
                    egui::WidgetType::DragValue,
                    &lane_name,
                ));
            }
            done
        }
    }
}

/// The type menu; returns the newly picked type.
fn type_menu(ui: &mut egui::Ui, id: egui::Id, current: MetadataType, name: &str) -> Option<MetadataType> {
    let mut picked = None;
    let response = egui::ComboBox::from_id_salt(id)
        .selected_text(current.name())
        .width(ui.spacing().interact_size.x * 1.5)
        .show_ui(ui, |ui| {
            for ty in MetadataType::ALL {
                if ui.selectable_label(ty == current, ty.name()).clicked() && ty != current {
                    picked = Some(ty);
                }
            }
        })
        .response;
    crate::a11y_audit::name(response, egui::WidgetType::ComboBox, name);
    picked
}

/// The Inspector's metadata section for `entity`: one row per entry (key, type, value, Remove)
/// and an add row. Edits apply only in the pass egui keeps.
#[tracing::instrument(target = "regia_editor", skip_all, name = "inspector_metadata")]
pub(crate) fn section(ui: &mut egui::Ui, world: &mut World, entity: Entity) {
    let list = entries(world, entity);
    let mut action = None;
    let header = egui::CollapsingHeader::new(tr!(
        "ed-inspector-metadata-count",
        "Metadata ({ $count })",
        count = list.len()
    ))
    .id_salt(("entity_metadata", entity.to_bits()))
    .default_open(!list.is_empty());
    header.show(ui, |ui| {
        for (index, entry) in list.iter().enumerate() {
            let row = ui.make_persistent_id(("metadata_row", entity.to_bits(), index));
            ui.horizontal(|ui| {
                // The key: edited in a buffer, renamed when the field loses focus.
                let mut key = ui
                    .data(|data| data.get_temp::<String>(row.with("key")))
                    .unwrap_or_else(|| entry.key.clone());
                let response = ui.add(
                    crate::controls::floor_singleline(ui, &mut key)
                        .desired_width(ui.spacing().text_edit_width * 0.6),
                );
                let response = crate::a11y_audit::name(
                    response,
                    egui::WidgetType::TextEdit,
                    &tr!(
                        "ed-inspector-metadata-key-of",
                        "Key { $key }",
                        key = entry.key.as_str()
                    ),
                );
                if response.lost_focus() {
                    ui.data_mut(|data| data.remove::<String>(row.with("key")));
                    if key != entry.key {
                        action = Some(Action::Rename(entry.key.clone(), key));
                    }
                } else if response.has_focus() {
                    ui.data_mut(|data| data.insert_temp(row.with("key"), key));
                }
                let type_name = tr!(
                    "ed-inspector-metadata-type-of",
                    "Type of { $key }",
                    key = entry.key.as_str()
                );
                if let Some(ty) = type_menu(ui, row.with("type"), entry.value.ty(), &type_name) {
                    action = Some(Action::Set(entry.key.clone(), entry.value.converted(ty)));
                }
                // The value: edited in a buffer until the gesture ends, then one undo step.
                let mut value = ui
                    .data(|data| data.get_temp::<MetadataValue>(row.with("value")))
                    .filter(|buffered| buffered.ty() == entry.value.ty())
                    .unwrap_or_else(|| entry.value.clone());
                if value_editor(ui, &mut value, &entry.key) {
                    ui.data_mut(|data| data.remove::<MetadataValue>(row.with("value")));
                    if value != entry.value {
                        action = Some(Action::Set(entry.key.clone(), value));
                    }
                } else if value != entry.value {
                    ui.data_mut(|data| data.insert_temp(row.with("value"), value));
                }
                let remove = ui.button(tr!("ed-inspector-metadata-remove", "Remove"));
                let remove = crate::a11y_audit::name(
                    remove,
                    egui::WidgetType::Button,
                    &tr!(
                        "ed-inspector-metadata-remove-key",
                        "Remove metadata { $key }",
                        key = entry.key.as_str()
                    ),
                );
                if remove.clicked() {
                    action = Some(Action::Remove(entry.key.clone()));
                }
            });
        }
        if let Some(added) = add_row(ui, entity, &list) {
            action = Some(added);
        }
        let error_id = ui.make_persistent_id(("metadata_error", entity.to_bits()));
        if let Some(message) = ui.data(|data| data.get_temp::<String>(error_id)) {
            ui.colored_label(ui.visuals().error_fg_color, message);
        }
    });
    let Some(action) = action else {
        return;
    };
    if ui.ctx().will_discard() {
        return;
    }
    let result = match action {
        Action::Add(key, value) => add(world, entity, &key, value),
        Action::Set(key, value) => set(world, entity, &key, value),
        Action::Rename(from, to) => rename(world, entity, &from, &to),
        Action::Remove(key) => remove(world, entity, &key),
    };
    let error_id = ui.make_persistent_id(("metadata_error", entity.to_bits()));
    ui.data_mut(|data| match result {
        Ok(_) => {
            data.remove::<String>(error_id);
        }
        Err(err) => {
            data.insert_temp(error_id, err.message);
        }
    });
}

/// The add row: a key field, a type menu and **Add**. Returns the add action when pressed.
fn add_row(ui: &mut egui::Ui, entity: Entity, list: &[MetadataEntry]) -> Option<Action> {
    let id = ui.make_persistent_id(("metadata_add", entity.to_bits()));
    let mut key = ui
        .data(|data| data.get_temp::<String>(id.with("key")))
        .unwrap_or_default();
    let mut ty = ui
        .data(|data| data.get_temp::<MetadataType>(id.with("type")))
        .unwrap_or(MetadataType::Text);
    let mut action = None;
    ui.horizontal(|ui| {
        let response = ui.add(
            crate::controls::floor_singleline(ui, &mut key)
                .hint_text(tr!("ed-inspector-metadata-new-key", "new key"))
                .desired_width(ui.spacing().text_edit_width * 0.6),
        );
        let response = crate::a11y_audit::name(
            response,
            egui::WidgetType::TextEdit,
            &tr!("ed-inspector-metadata-new-key-name", "New metadata key"),
        );
        let entered = response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        if let Some(picked) = type_menu(
            ui,
            id.with("type_menu"),
            ty,
            &tr!("ed-inspector-metadata-new-type", "New metadata type"),
        ) {
            ty = picked;
        }
        let add = ui.add_enabled(
            list.len() < METADATA_ENTRIES_MAX,
            egui::Button::new(tr!("ed-inspector-metadata-add", "Add")),
        );
        let add = crate::a11y_audit::name(
            add,
            egui::WidgetType::Button,
            &tr!("ed-inspector-metadata-add-entry", "Add metadata entry"),
        )
        .on_hover_text(tr!(
            "ed-inspector-metadata-add-hover",
            "Add a typed key and value saved with the level and readable from scripts"
        ));
        if add.clicked() || entered {
            let trimmed = key.trim();
            let wanted = if trimmed.is_empty() {
                let existing = EntityMetadata {
                    entries: list.to_vec(),
                };
                existing.free_key("key")
            } else {
                trimmed.to_owned()
            };
            action = Some(Action::Add(wanted, MetadataValue::default_of(ty)));
            key.clear();
        }
    });
    ui.data_mut(|data| {
        data.insert_temp(id.with("key"), key);
        data.insert_temp(id.with("type"), ty);
    });
    action
}

// ---------------------------------------------------------------------------------------------
// Agent methods
// ---------------------------------------------------------------------------------------------

/// A value as JSON: a boolean, a number, a string or `[x, y, z]`.
#[must_use]
pub fn value_json(value: &MetadataValue) -> Value {
    match value {
        MetadataValue::Bool(b) => json!(b),
        MetadataValue::Int(i) => json!(i),
        MetadataValue::Float(f) => json!(f),
        MetadataValue::Text(s) => json!(s),
        MetadataValue::Vec3(v) => json!([v.x, v.y, v.z]),
    }
}

/// A value from JSON with an optional type name. Without one, the JSON kind decides: a boolean,
/// an integer, any other number (float), a string, or a 3-number array (vec3).
fn value_param(value: &Value, ty: Option<&str>) -> Result<MetadataValue, RpcError> {
    let ty = match ty {
        Some(name) => Some(MetadataType::from_name(name).ok_or_else(|| {
            err(
                "metadata_type_unknown",
                format!("type {name:?} is not one of bool, int, float, text, vec3"),
            )
        })?),
        None => None,
    };
    let mismatch = |want: &str| err("metadata_value_invalid", format!("value {value} is not {want}"));
    let vec3 = |value: &Value| -> Option<Vec3> {
        let items = value.as_array()?;
        let lanes: Vec<f32> = items
            .iter()
            .map(|v| v.as_f64().map(|v| v as f32))
            .collect::<Option<_>>()?;
        match lanes[..] {
            [x, y, z] => Some(Vec3::new(x, y, z)),
            _ => None,
        }
    };
    let ty = match ty {
        Some(ty) => ty,
        None => match value {
            Value::Bool(_) => MetadataType::Bool,
            Value::Number(n) if n.is_i64() => MetadataType::Int,
            Value::Number(_) => MetadataType::Float,
            Value::String(_) => MetadataType::Text,
            Value::Array(_) => MetadataType::Vec3,
            _ => return Err(mismatch("a boolean, number, string or [x, y, z]")),
        },
    };
    Ok(match ty {
        MetadataType::Bool => MetadataValue::Bool(value.as_bool().ok_or_else(|| mismatch("a boolean"))?),
        MetadataType::Int => MetadataValue::Int(value.as_i64().ok_or_else(|| mismatch("an integer"))?),
        MetadataType::Float => MetadataValue::Float(value.as_f64().ok_or_else(|| mismatch("a number"))?),
        MetadataType::Text => {
            MetadataValue::Text(value.as_str().ok_or_else(|| mismatch("a string"))?.to_owned())
        }
        MetadataType::Vec3 => MetadataValue::Vec3(vec3(value).ok_or_else(|| mismatch("[x, y, z]"))?),
    })
}

fn err(code: &str, message: impl Into<String>) -> RpcError {
    PanelError::new(code, message).rpc(HINT)
}

fn key_param(params: &Value) -> Result<&str, RpcError> {
    params
        .get("key")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::wrong_type("key", "a string"))
}

fn entries_json(list: &[MetadataEntry]) -> Value {
    Value::Array(
        list.iter()
            .map(|entry| json!({ "key": entry.key, "type": entry.value.ty().name(), "value": value_json(&entry.value) }))
            .collect(),
    )
}

/// `editor.metadata_list`.
fn metadata_list(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let list = entries(world, entity);
    Ok(json!({ "count": list.len(), "entries": entries_json(&list) }))
}

/// `editor.metadata_set`.
fn metadata_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let key = key_param(params)?;
    let ty = match params.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::String(ty)) => Some(ty.as_str()),
        Some(_) => return Err(RpcError::wrong_type("type", "a string")),
    };
    let edit = match (params.get("rename"), params.get("value")) {
        (Some(Value::String(to)), None) => rename(world, entity, key, to),
        (Some(_), None) => return Err(RpcError::wrong_type("rename", "a string")),
        (Some(_), Some(_)) => {
            return Err(err("metadata_bad_params", "give `value` or `rename`, not both"));
        }
        (None, Some(value)) => {
            let value = value_param(value, ty)?;
            set(world, entity, key, value)
        }
        (None, None) => match ty.map(MetadataType::from_name) {
            // A type alone converts the existing value (the row's type menu).
            Some(Some(ty)) => {
                let current = world
                    .get::<EntityMetadata>(entity)
                    .and_then(|metadata| metadata.get(key).cloned())
                    .ok_or_else(|| {
                        err(
                            "metadata_missing",
                            format!("the entity has no metadata key {key:?}"),
                        )
                    })?;
                set(world, entity, key, current.converted(ty))
            }
            Some(None) => {
                return Err(err(
                    "metadata_type_unknown",
                    format!(
                        "type {:?} is not one of bool, int, float, text, vec3",
                        ty.unwrap_or_default()
                    ),
                ));
            }
            None => {
                return Err(err("metadata_bad_params", "give `value`, `type` or `rename`"));
            }
        },
    }
    .map_err(|e| e.rpc(HINT))?;
    let value = world
        .get::<EntityMetadata>(entity)
        .and_then(|metadata| metadata.get(&edit.key))
        .map(|value| json!({ "type": value.ty().name(), "value": value_json(value) }))
        .unwrap_or(Value::Null);
    Ok(json!({
        "key": edit.key,
        "entry": value,
        "previous": edit.previous.as_ref().map(value_json),
        "changed": edit.changed,
        "undoable": edit.undoable,
    }))
}

/// `editor.metadata_remove`.
fn metadata_remove(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let entity = crate::undo_agent::live_entity(world, params, "entity")?;
    let key = key_param(params)?;
    let edit = remove(world, entity, key).map_err(|e| e.rpc(HINT))?;
    Ok(json!({
        "key": edit.key,
        "previous": edit.previous.as_ref().map(value_json),
        "undoable": edit.undoable,
    }))
}

const ENTITY: ParamSchema = ParamSchema {
    name: "entity",
    kind: "number",
    required: true,
    description: "The entity whose metadata to read or edit.",
};
const KEY: ParamSchema = ParamSchema {
    name: "key",
    kind: "string",
    required: true,
    description: "The entry's key (1-128 bytes, no control characters, no leading or trailing spaces).",
};

const LIST_PARAMS: &[ParamSchema] = &[ENTITY];
const SET_PARAMS: &[ParamSchema] = &[
    ENTITY,
    KEY,
    ParamSchema {
        name: "value",
        kind: "any",
        required: false,
        description: "The new value: a boolean, a number, a string or [x, y, z]. Without `type` the JSON kind picks \
            the type (an integer is int, another number float).",
    },
    ParamSchema {
        name: "type",
        kind: "string",
        required: false,
        description: "bool, int, float, text or vec3. With `value` it types the value; alone it converts the existing \
            entry's value (the row's type menu).",
    },
    ParamSchema {
        name: "rename",
        kind: "string",
        required: false,
        description: "A new key for the existing entry, keeping its value and place.",
    },
];
const REMOVE_PARAMS: &[ParamSchema] = &[ENTITY, KEY];

/// The methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.metadata_list",
                tool: "metadata_list",
                description: "The entity's metadata (the Inspector's Metadata section): typed key and value entries \
                    saved with the level and readable from scripts, in order.",
                params: LIST_PARAMS,
                result: "{ count, entries: [{ key, type, value }] }",
                mutating: false,
                permission: Permission::Read,
            },
            metadata_list as Handler,
        ),
        (
            MethodSchema {
                name: "editor.metadata_set",
                tool: "metadata_set",
                description: "Adds or changes one metadata entry of an entity: `value` sets it (a new key is appended), \
                    `type` alone converts the existing value, `rename` changes the key. One undo step; an equal \
                    value writes nothing.",
                params: SET_PARAMS,
                result: "{ key, entry: { type, value }, previous, changed, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            metadata_set as Handler,
        ),
        (
            MethodSchema {
                name: "editor.metadata_remove",
                tool: "metadata_remove",
                description: "Removes one metadata entry of an entity. One undo step.",
                params: REMOVE_PARAMS,
                result: "{ key, previous, undoable }",
                mutating: true,
                permission: Permission::EditScene,
            },
            metadata_remove as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use regia_scene::prelude::Name;

    use super::*;

    fn world() -> regia_app::App {
        let mut app = regia_app::App::new();
        app.add_plugins(regia_scene::ScenePlugin);
        app.init_resource::<crate::command::UndoStack>();
        app
    }

    fn call(world: &mut World, method: &str, params: &Value) -> Result<Value, RpcError> {
        let handler = crate::agent_ext::all_methods()
            .into_iter()
            .find(|(schema, _)| schema.name == method)
            .map(|(_, handler)| handler)
            .unwrap_or_else(|| panic!("{method} is registered"));
        handler(world, params)
    }

    fn depth(world: &World) -> usize {
        world.resource::<crate::command::UndoStack>().undo_depth()
    }

    fn reason(error: &RpcError) -> String {
        error
            .data
            .as_ref()
            .and_then(|data| data.get("reason"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn keys(world: &World, entity: Entity) -> Vec<String> {
        entries(world, entity)
            .into_iter()
            .map(|entry| entry.key)
            .collect()
    }

    #[test]
    fn metadata_edits_are_one_undo_step_each_through_the_methods() {
        let mut app = world();
        let world = app.world_mut();
        let entity = world.spawn(Name::new("Chest")).id();
        let id = entity.to_bits();
        let start = depth(world);

        // editor.metadata_set: a new key adds the component, one step.
        let set = call(
            world,
            "editor.metadata_set",
            &json!({ "entity": id, "key": "quest", "value": "q7" }),
        )
        .expect("set");
        assert_eq!(set["entry"], json!({ "type": "text", "value": "q7" }));
        assert_eq!(set["previous"], Value::Null);
        assert_eq!(set["changed"], json!(true));
        assert_eq!(set["undoable"], json!(start + 1));
        call(
            world,
            "editor.metadata_set",
            &json!({ "entity": id, "key": "weight", "value": 3 }),
        )
        .expect("int");
        call(
            world,
            "editor.metadata_set",
            &json!({ "entity": id, "key": "offset", "value": [1.0, 2.0, 3.0] }),
        )
        .expect("vec3");
        assert_eq!(depth(world), start + 3);
        assert_eq!(keys(world, entity), ["quest", "weight", "offset"]);

        // An equal value writes nothing.
        let same = call(
            world,
            "editor.metadata_set",
            &json!({ "entity": id, "key": "weight", "value": 3 }),
        )
        .expect("same");
        assert_eq!(same["changed"], json!(false));
        assert_eq!(depth(world), start + 3);

        // `type` alone converts the value; `rename` keeps the value and place.
        let converted = call(
            world,
            "editor.metadata_set",
            &json!({ "entity": id, "key": "weight", "type": "float" }),
        )
        .expect("type");
        assert_eq!(converted["entry"], json!({ "type": "float", "value": 3.0 }));
        assert_eq!(converted["previous"], json!(3));
        let renamed = call(
            world,
            "editor.metadata_set",
            &json!({ "entity": id, "key": "weight", "rename": "mass" }),
        )
        .expect("rename");
        assert_eq!(renamed["key"], json!("mass"));
        assert_eq!(keys(world, entity), ["quest", "mass", "offset"]);
        assert_eq!(depth(world), start + 5);

        // editor.metadata_list.
        let list = call(world, "editor.metadata_list", &json!({ "entity": id })).expect("list");
        assert_eq!(list["count"], json!(3));
        assert_eq!(
            list["entries"][2],
            json!({ "key": "offset", "type": "vec3", "value": [1.0, 2.0, 3.0] })
        );

        // editor.metadata_remove.
        let removed = call(
            world,
            "editor.metadata_remove",
            &json!({ "entity": id, "key": "quest" }),
        )
        .expect("remove");
        assert_eq!(removed["previous"], json!("q7"));
        assert_eq!(removed["undoable"], json!(start + 6));
        assert_eq!(keys(world, entity), ["mass", "offset"]);

        // Refusals change nothing.
        let refusals = [
            (json!({ "entity": id, "key": "quest" }), "metadata_missing", true),
            (
                json!({ "entity": id, "key": " pad", "value": 1 }),
                "metadata_key_invalid",
                false,
            ),
            (
                json!({ "entity": id, "key": "mass", "rename": "offset" }),
                "metadata_key_taken",
                false,
            ),
            (
                json!({ "entity": id, "key": "x", "value": 1, "type": "colour" }),
                "metadata_type_unknown",
                false,
            ),
            (
                json!({ "entity": id, "key": "x", "value": "a", "type": "int" }),
                "metadata_value_invalid",
                false,
            ),
            (
                json!({ "entity": id, "key": "x", "value": 1, "rename": "y" }),
                "metadata_bad_params",
                false,
            ),
            (json!({ "entity": id, "key": "x" }), "metadata_bad_params", false),
        ];
        for (params, code, is_remove) in refusals {
            let error = if is_remove {
                call(world, "editor.metadata_remove", &params)
            } else {
                call(world, "editor.metadata_set", &params)
            }
            .expect_err(code);
            assert_eq!(reason(&error), code, "{params}");
        }
        assert_eq!(depth(world), start + 6);

        // Undo walks back one edit at a time, to an entity without the component.
        assert!(crate::command::undo_world(world));
        assert_eq!(keys(world, entity), ["quest", "mass", "offset"]);
        assert!(crate::command::undo_world(world));
        assert_eq!(keys(world, entity), ["quest", "weight", "offset"]);
        assert!(crate::command::undo_world(world));
        assert_eq!(
            world
                .get::<EntityMetadata>(entity)
                .and_then(|m| m.get("weight").cloned()),
            Some(MetadataValue::Int(3))
        );
        for _ in 0..3 {
            assert!(crate::command::undo_world(world));
        }
        assert!(
            world.get::<EntityMetadata>(entity).is_none(),
            "the first set added the component"
        );
        assert!(crate::command::redo_world(world));
        assert_eq!(keys(world, entity), ["quest"]);
    }

    #[test]
    fn metadata_limits_refuse_without_changing_values_or_undo() {
        let mut app = world();
        let world = app.world_mut();
        let entity = world.spawn(Name::new("Full")).id();
        world.entity_mut(entity).insert(EntityMetadata {
            entries: (0..METADATA_ENTRIES_MAX)
                .map(|i| MetadataEntry {
                    key: format!("key{i}"),
                    value: MetadataValue::Int(i as i64),
                })
                .collect(),
        });
        let id = entity.to_bits();
        let start = depth(world);
        let before = entries(world, entity);
        for (params, code) in [
            (
                json!({ "entity": id, "key": "overflow", "value": true }),
                "metadata_full",
            ),
            (
                json!({ "entity": id, "key": "key0", "value": "x".repeat(regia_scene::entity_data::METADATA_TEXT_MAX + 1) }),
                "metadata_value_invalid",
            ),
        ] {
            let error = call(world, "editor.metadata_set", &params).expect_err(code);
            assert_eq!(reason(&error), code);
            assert_eq!(entries(world, entity), before);
            assert_eq!(depth(world), start);
        }
        // Replacing an existing entry at capacity remains valid, including the text boundary.
        let text = "x".repeat(regia_scene::entity_data::METADATA_TEXT_MAX);
        call(
            world,
            "editor.metadata_set",
            &json!({ "entity": id, "key": "key0", "value": text }),
        )
        .expect("replace at capacity");
        assert_eq!(entries(world, entity).len(), METADATA_ENTRIES_MAX);
        assert_eq!(depth(world), start + 1);
        assert!(crate::command::undo_world(world));
        assert_eq!(entries(world, entity), before);

        // Non-finite Rust values cannot enter the component through the Inspector edit path.
        let error = set(world, entity, "key0", MetadataValue::Float(f64::NAN)).expect_err("finite");
        assert_eq!(error.code, "metadata_value_invalid");
        assert_eq!(entries(world, entity), before);
        assert_eq!(depth(world), start);
    }

    #[test]
    fn adding_a_taken_key_is_refused_and_keeps_the_old_value() {
        let mut app = world();
        let world = app.world_mut();
        let entity = world.spawn(Name::new("Chest")).id();
        add(world, entity, "quest", MetadataValue::Text("q7".into())).expect("add");
        let after_add = depth(world);
        let refused = add(world, entity, "quest", MetadataValue::Int(0)).expect_err("taken");
        assert_eq!(refused.code, "metadata_key_taken");
        assert_eq!(
            entries(world, entity),
            [MetadataEntry {
                key: "quest".into(),
                value: MetadataValue::Text("q7".into()),
            }],
            "the existing value is kept"
        );
        assert_eq!(depth(world), after_add, "a refused add pushes no undo entry");
        add(world, entity, "weight", MetadataValue::Int(2)).expect("a free key adds");
        assert_eq!(depth(world), after_add + 1);
    }

    #[test]
    fn the_metadata_section_names_every_control() {
        let mut app = world();
        let world = app.world_mut();
        let entity = world.spawn(Name::new("Chest")).id();
        set(world, entity, "quest", MetadataValue::Text("q7".into())).expect("set");
        set(world, entity, "offset", MetadataValue::Vec3(Vec3::ONE)).expect("set");
        let depth_before = depth(world);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut labels = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| section(ui, world, entity));
            output.textures_delta.clear();
            labels = output
                .platform_output
                .accesskit_update
                .map(|update| {
                    update
                        .nodes
                        .iter()
                        .filter_map(|(_, node)| node.label().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default();
        }
        for name in [
            "Key quest",
            "Type of quest",
            "Value of quest",
            "Remove metadata quest",
            "x of offset",
            "New metadata key",
            "New metadata type",
            "Add metadata entry",
        ] {
            assert!(
                labels.iter().any(|label| label == name),
                "{name} missing in {labels:?}"
            );
        }
        assert_eq!(depth(world), depth_before, "drawing edits nothing");
    }
}
