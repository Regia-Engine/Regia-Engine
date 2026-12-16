// SPDX-License-Identifier: MPL-2.0
//! The agent surface of the Inspector header (ADR-12781): `editor.inspector_rename` (the name
//! field), `editor.inspector_sections` (Expand all, Collapse all, Open modified and the stored
//! open state) and `editor.inspector_reveal` (scroll to a field and highlight it).

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::ecs::entity::Entity;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::{rename, reveal, sections};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// An error with a lowercase `reason` code in its data.
fn reason(mut err: RpcError, code: &str) -> RpcError {
    match err.data.as_mut() {
        Some(Value::Object(data)) => {
            data.insert("reason".into(), Value::String(code.to_owned()));
        }
        _ => err.data = Some(json!({ "reason": code })),
    }
    err
}

/// The `entity` parameter, or the entity the Inspector shows when it is absent.
fn target(world: &mut World, params: &Value) -> Result<Entity, RpcError> {
    match params.get("entity").filter(|v| !v.is_null()) {
        Some(value) => {
            let Some(bits) = value.as_u64() else {
                return Err(reason(
                    RpcError::invalid_params("`entity` must be an entity id"),
                    "entity_required",
                ));
            };
            crate::command::resolve_entity(world, bits).ok_or_else(|| {
                reason(
                    RpcError::not_found(
                        format!("entity {bits} does not exist"),
                        "use scene.query_entities",
                    ),
                    "entity_gone",
                )
            })
        }
        None => sections::inspected_entity(world).ok_or_else(|| {
            reason(
                RpcError::invalid_params("nothing is selected; select an entity or pass `entity`"),
                "nothing_selected",
            )
        }),
    }
}

/// A required string parameter.
fn string_param<'a>(params: &'a Value, name: &str, code: &str) -> Result<&'a str, RpcError> {
    params.get(name).and_then(Value::as_str).ok_or_else(|| {
        reason(
            RpcError::invalid_params(format!("`{name}` must be a string")),
            code,
        )
    })
}

/// `editor.inspector_rename`.
fn editor_inspector_rename(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let name = string_param(params, "name", "name_required")?.to_owned();
    let entity = target(world, params)?;
    let changed = rename::rename_checked(world, entity, &name)
        .map_err(|(code, message)| reason(RpcError::invalid_params(message), code))?;
    Ok(json!({
        "entity": entity.to_bits(),
        "name": crate::outliner::display_name(world, entity),
        "changed": changed,
    }))
}

/// `editor.inspector_sections`.
fn editor_inspector_sections(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mode_name = params.get("mode").and_then(Value::as_str).unwrap_or("read");
    let mode = match mode_name {
        "read" => None,
        other => Some(mode_param(other)?),
    };
    let entity = target(world, params)?;
    sections::ensure_loaded(world);
    let saves = world.resource::<sections::InspectorSections>().saves;
    let changed = mode.map_or(0, |mode| sections::set_all(world, entity, mode));
    let saved = world.resource::<sections::InspectorSections>().saves > saves;
    let rows: Vec<Value> = sections::report(world, entity)
        .into_iter()
        .map(|(section, open)| {
            json!({
                "type": section.type_path,
                "category": section.category,
                "open": open,
                "modified": section.modified,
            })
        })
        .collect();
    Ok(json!({
        "entity": entity.to_bits(),
        "mode": mode_name,
        "changed": changed,
        "saved": saved,
        "sections": rows,
    }))
}

/// The `mode` parameter of `editor.inspector_sections` (other than `read`).
fn mode_param(name: &str) -> Result<sections::SectionsMode, RpcError> {
    sections::SectionsMode::parse(name).ok_or_else(|| {
        reason(
            RpcError::invalid_params(format!(
                "unknown mode {name}; use read, expand, collapse or modified"
            )),
            "mode_unknown",
        )
    })
}

/// `editor.inspector_reveal`.
fn editor_inspector_reveal(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let component = string_param(params, "type", "type_required")?.to_owned();
    let path = string_param(params, "path", "path_required")?.to_owned();
    let entity = match params.get("entity").filter(|v| !v.is_null()) {
        Some(_) => Some(target(world, params)?),
        None => None,
    };
    let revealed = reveal::request_reveal(world, entity, &component, &path).map_err(|(code, message)| {
        let err = if code == "entity_gone" {
            RpcError::not_found(message, "use scene.query_entities")
        } else {
            RpcError::invalid_params(message)
        };
        reason(err, code)
    })?;
    Ok(json!({
        "entity": revealed.entity.to_bits(),
        "type": revealed.type_path,
        "path": revealed.path,
        "category": revealed.category,
    }))
}

/// The agent surface: `editor.inspector_rename`, `editor.inspector_sections`,
/// `editor.inspector_reveal` (`book/agents/inspector.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.inspector_rename",
                tool: "inspector_rename",
                description: "Renames an entity as the Inspector's name field does (default: the \
                    entity the Inspector shows), with the Outliner's rules: a blank name is \
                    refused, and an entity marked unique cannot take a name another entity has. \
                    One undo step; an unchanged name pushes nothing (changed: false).",
                params: &[
                    ParamSchema {
                        name: "name",
                        kind: "string",
                        required: true,
                        description: "The new name.",
                    },
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: false,
                        description: "Entity id (default: the Inspector's entity).",
                    },
                ],
                result: "{ entity, name, changed }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_inspector_rename as Handler,
        ),
        (
            MethodSchema {
                name: "editor.inspector_sections",
                tool: "inspector_sections",
                description: "Reads or sets which Inspector sections (component headers and their \
                    @Category sub-headers) are open for an entity (default: the entity the \
                    Inspector shows), as the header's Expand all, Collapse all and Open modified \
                    do. mode: read (default), expand, collapse, or modified (opens exactly the \
                    sections holding a field that differs from its default). The state is per \
                    component kind and per user (inspector_sections.ron in the user config \
                    directory); view state, not undoable.",
                params: &[
                    ParamSchema {
                        name: "mode",
                        kind: "string",
                        required: false,
                        description: "read (default), expand, collapse or modified.",
                    },
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: false,
                        description: "Entity id (default: the Inspector's entity).",
                    },
                ],
                result: "{ entity, mode, changed, saved, sections: [{ type, category, open, modified }] }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_inspector_sections as Handler,
        ),
        (
            MethodSchema {
                name: "editor.inspector_reveal",
                tool: "inspector_reveal",
                description: "Reveals one field in the Inspector: selects the entity (default: the \
                    entity the Inspector shows), clears the Inspector search, opens the component \
                    and the field's categories, scrolls the row into view and highlights it \
                    briefly. editor.config_warnings gives each warning's field as { type, path }. \
                    View state, not undoable.",
                params: &[
                    ParamSchema {
                        name: "type",
                        kind: "string",
                        required: true,
                        description: "Component type path or short name.",
                    },
                    ParamSchema {
                        name: "path",
                        kind: "string",
                        required: true,
                        description: "Reflect path of the field (intensity, shadow.bias).",
                    },
                    ParamSchema {
                        name: "entity",
                        kind: "integer",
                        required: false,
                        description: "Entity id (default: the Inspector's entity).",
                    },
                ],
                result: "{ entity, type, path, category }",
                mutating: true,
                permission: Permission::EditScene,
            },
            editor_inspector_reveal as Handler,
        ),
    ]
}
