// SPDX-License-Identifier: MPL-2.0
//! Editor agent methods for project-wide shared material values (MAT-07, ADR-14897):
//! `editor.shared_values_create`, `editor.shared_values_open`, `editor.shared_values_state`,
//! `editor.shared_values_edit`, `editor.shared_values_save`, and `editor.shared_value_refs`.

use regia_agent::protocol::{INTERNAL_ERROR, INVALID_PARAMS, NOT_FOUND, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use regia_matgraph::{ParamRange, ParamValue, SharedParamDecl, SharedParamScope};
use serde_json::{Value, json};

use super::resolve_path;
use super::shared_values::{self, SharedValuesEditor};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

const fn p(name: &'static str, kind: &'static str, required: bool, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

const fn m(
    name: &'static str,
    tool: &'static str,
    description: &'static str,
    params: &'static [ParamSchema],
    result: &'static str,
    mutating: bool,
) -> MethodSchema {
    MethodSchema {
        name,
        tool,
        description,
        params,
        result,
        mutating,
        permission: if mutating {
            Permission::EditScene
        } else {
            Permission::Read
        },
    }
}

/// Shared-material-values editor agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.shared_values_create",
                "shared_values_create",
                "Create a new .matparams.ron shared material values asset, open it in the editor and register it live.",
                &const {
                    [
                        p(
                            "path",
                            "string",
                            true,
                            "Project-relative (assets/…) or absolute .matparams.ron path.",
                        ),
                        p("name", "string", false, "Display name of the set."),
                        p("description", "string", false, "Optional description."),
                        p(
                            "entries",
                            "array",
                            false,
                            "Initial entries: [{ name, value, category?, tooltip?, range? }].",
                        ),
                        p(
                            "scope",
                            "string",
                            false,
                            "Reset scope: project (default) or level.",
                        ),
                    ]
                },
                "{ path, key, name, scope, entries, revision }",
                true,
            ),
            shared_values_create as Handler,
        ),
        (
            m(
                "editor.shared_values_open",
                "shared_values_open",
                "Open an existing .matparams.ron shared material values asset in the editor and register it live.",
                &const {
                    [p(
                        "path",
                        "string",
                        true,
                        "Project-relative (assets/…) or absolute .matparams.ron path.",
                    )]
                },
                "{ path, key, name, scope, entries, revision }",
                true,
            ),
            shared_values_open as Handler,
        ),
        (
            m(
                "editor.shared_values_state",
                "shared_values_state",
                "Inspect the open .matparams.ron shared material values asset, its entries, scope, dirty flag and optional RON text.",
                &const {
                    [p(
                        "ron",
                        "boolean",
                        false,
                        "Include the serialized .matparams.ron text.",
                    )]
                },
                "{ path, key, name, description, scope, dirty, revision, entries, ron? }",
                false,
            ),
            shared_values_state as Handler,
        ),
        (
            m(
                "editor.shared_values_edit",
                "shared_values_edit",
                "One undoable edit of the open .matparams.ron set. op: add, set_default, set_meta, rename (updates all referencing materials), reorder, delete (converts reading nodes into constants with last default), set_scope.",
                &const {
                    [
                        p(
                            "op",
                            "string",
                            true,
                            "add | set_default | set_meta | rename | reorder | delete | set_scope.",
                        ),
                        p("name", "string", false, "Entry name."),
                        p("to", "string", false, "New entry name (rename)."),
                        p(
                            "value",
                            "any",
                            false,
                            "Default value: float, 2/3/4-element float array, or tagged ParamValue (add, set_default).",
                        ),
                        p(
                            "category",
                            "string",
                            false,
                            "Optional editor category (add, set_meta).",
                        ),
                        p(
                            "tooltip",
                            "string",
                            false,
                            "Optional editor tooltip (add, set_meta).",
                        ),
                        p(
                            "range",
                            "object",
                            false,
                            "Optional { min, max, step } clamping range, or null to clear (add, set_meta).",
                        ),
                        p("index", "integer", false, "Target slot index (reorder)."),
                        p("scope", "string", false, "project | level (set_scope)."),
                        p(
                            "merge_key",
                            "string",
                            false,
                            "Coalescing undo key for continuous slider scrubs (set_default).",
                        ),
                    ]
                },
                "{ op, key, dirty, revision, updated_nodes?, converted_nodes?, entries }",
                true,
            ),
            shared_values_edit as Handler,
        ),
        (
            m(
                "editor.shared_values_save",
                "shared_values_save",
                "Save the open .matparams.ron shared material values asset atomically.",
                &const {
                    [p(
                        "path",
                        "string",
                        false,
                        "Save-as path (default: the open set's path).",
                    )]
                },
                "{ path, key, dirty }",
                true,
            ),
            shared_values_save as Handler,
        ),
        (
            m(
                "editor.shared_value_refs",
                "shared_value_refs",
                "Find every material graph node in the project (and open tabs) that reads a shared material values set or one specific entry.",
                &const {
                    [
                        p(
                            "set",
                            "string",
                            false,
                            "Project-relative or absolute .matparams.ron path (defaults to the open set).",
                        ),
                        p("entry", "string", false, "Optional entry name filter."),
                    ]
                },
                "{ set, entry, count, references: [{ graph, path, node, set_alias, entry, ty, open_tab }] }",
                false,
            ),
            shared_value_refs as Handler,
        ),
    ]
}

fn refused(msg: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        "shared_values_edit_refused",
        msg.into(),
        "inspect the open set with editor.shared_values_state and fix the parameters",
    )
}

fn save_failed(msg: impl Into<String>) -> RpcError {
    RpcError::new(
        INTERNAL_ERROR,
        "shared_values_save_failed",
        msg.into(),
        "verify the target path is inside the project and writable",
    )
}

fn not_open() -> RpcError {
    RpcError::new(
        NOT_FOUND,
        "shared_values_not_open",
        "no shared material values set is open",
        "open or create one with editor.shared_values_open or editor.shared_values_create",
    )
}

fn req_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    params
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("`{key}` (non-empty string) is required")))
}

fn parse_param_value(raw: &Value) -> Result<ParamValue, RpcError> {
    if let Some(n) = raw.as_f64() {
        return Ok(ParamValue::Float(n as f32));
    }
    if let Some(arr) = raw.as_array() {
        let mut nums = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(n) = item.as_f64() else {
                return Err(RpcError::invalid_params("`value` array elements must be numbers"));
            };
            nums.push(n as f32);
        }
        return match nums.as_slice() {
            [a, b] => Ok(ParamValue::Vec2([*a, *b])),
            [a, b, c] => Ok(ParamValue::Vec3([*a, *b, *c])),
            [a, b, c, d] => Ok(ParamValue::Vec4([*a, *b, *c, *d])),
            _ => Err(RpcError::invalid_params(
                "`value` array must have 2, 3, or 4 numeric components",
            )),
        };
    }
    serde_json::from_value::<ParamValue>(raw.clone()).map_err(|_| {
        RpcError::invalid_params(
            "`value` must be a number, a 2/3/4-element float array, or a tagged ParamValue object",
        )
    })
}

fn parse_range(raw: &Value) -> Result<Option<ParamRange>, RpcError> {
    if raw.is_null() {
        return Ok(None);
    }
    let range: ParamRange = serde_json::from_value(raw.clone())
        .map_err(|e| RpcError::invalid_params(format!("invalid `range`: {e}")))?;
    Ok(Some(range))
}

fn parse_decl(raw: &Value) -> Result<SharedParamDecl, RpcError> {
    let name = raw
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("entry `name` (non-empty string) is required"))?
        .to_string();
    let val = raw
        .get("value")
        .ok_or_else(|| RpcError::invalid_params("entry `value` is required"))?;
    let value = parse_param_value(val)?;
    let category = raw
        .get("category")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let tooltip = raw
        .get("tooltip")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let range = match raw.get("range") {
        None | Some(Value::Null) => None,
        Some(r) => parse_range(r)?,
    };
    Ok(SharedParamDecl {
        name,
        value,
        category,
        tooltip,
        range,
    })
}

fn parse_scope(params: &Value) -> Result<Option<SharedParamScope>, RpcError> {
    let Some(raw) = params.get("scope") else {
        return Ok(None);
    };
    let Some(s) = raw.as_str() else {
        return Err(RpcError::invalid_params(
            "`scope` must be \"project\" or \"level\"",
        ));
    };
    SharedParamScope::parse(s)
        .map(Some)
        .ok_or_else(|| RpcError::invalid_params(format!("unknown scope `{s}` (use project or level)")))
}

fn entries_json(ed: &SharedValuesEditor) -> Vec<Value> {
    ed.doc
        .params
        .iter()
        .enumerate()
        .map(|(slot, p)| {
            json!({
                "slot": slot,
                "name": p.name,
                "value": serde_json::to_value(p.value).unwrap_or(Value::Null),
                "category": p.category,
                "tooltip": p.tooltip,
                "range": p.range.map(|r| json!({ "min": r.min, "max": r.max, "step": r.step })),
            })
        })
        .collect()
}

fn shared_values_create(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = req_str(params, "path")?;
    let name = params.get("name").and_then(Value::as_str).map(str::to_string);
    let description = params
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_string);
    let scope = parse_scope(params)?.unwrap_or_default();
    let mut entries = Vec::new();
    if let Some(raw_entries) = params.get("entries") {
        let Some(arr) = raw_entries.as_array() else {
            return Err(RpcError::invalid_params("`entries` must be an array"));
        };
        for item in arr {
            entries.push(parse_decl(item)?);
        }
    }
    let (abs, key) =
        shared_values::create_set(world, path, name, description, entries, scope).map_err(refused)?;
    let ed = world.get_resource::<SharedValuesEditor>().ok_or_else(not_open)?;
    Ok(json!({
        "path": abs.display().to_string(),
        "key": key,
        "name": ed.doc.name,
        "scope": ed.scope.as_str(),
        "entries": entries_json(ed),
        "revision": ed.revision,
    }))
}

fn shared_values_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = req_str(params, "path")?;
    let (abs, key) = shared_values::open_set(world, path).map_err(refused)?;
    let ed = world.get_resource::<SharedValuesEditor>().ok_or_else(not_open)?;
    Ok(json!({
        "path": abs.display().to_string(),
        "key": key,
        "name": ed.doc.name,
        "scope": ed.scope.as_str(),
        "entries": entries_json(ed),
        "revision": ed.revision,
    }))
}

fn shared_values_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let ed = world
        .get_resource::<SharedValuesEditor>()
        .filter(|e| e.is_open())
        .ok_or_else(not_open)?;
    let include_ron = params.get("ron").and_then(Value::as_bool).unwrap_or(false);
    let mut out = json!({
        "path": ed.path.as_ref().map(|p| p.display().to_string()),
        "key": ed.key(),
        "name": ed.doc.name,
        "description": ed.doc.description,
        "scope": ed.scope.as_str(),
        "dirty": ed.dirty(),
        "revision": ed.revision,
        "entries": entries_json(ed),
    });
    if include_ron
        && let Ok(ron) = ed.doc.to_ron()
        && let Some(obj) = out.as_object_mut()
    {
        obj.insert("ron".into(), json!(ron));
    }
    Ok(out)
}

fn shared_values_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !world
        .get_resource::<SharedValuesEditor>()
        .is_some_and(SharedValuesEditor::is_open)
    {
        return Err(not_open());
    }
    let op = req_str(params, "op")?;
    let mut extra = serde_json::Map::new();
    match op {
        "add" => {
            let decl = parse_decl(params)?;
            shared_values::add_entry(world, decl).map_err(refused)?;
        }
        "set_default" => {
            let name = req_str(params, "name")?;
            let raw_val = params
                .get("value")
                .ok_or_else(|| RpcError::invalid_params("`value` is required"))?;
            let value = parse_param_value(raw_val)?;
            let merge_key = params
                .get("merge_key")
                .and_then(Value::as_str)
                .map(str::to_string);
            shared_values::set_entry_default(world, name, value, merge_key).map_err(refused)?;
        }
        "set_meta" => {
            let name = req_str(params, "name")?;
            let category = params.get("category").and_then(Value::as_str).map(str::to_string);
            let tooltip = params.get("tooltip").and_then(Value::as_str).map(str::to_string);
            let range = match params.get("range") {
                None => None,
                Some(r) => Some(parse_range(r)?),
            };
            shared_values::set_entry_metadata(world, name, category, tooltip, range).map_err(refused)?;
        }
        "rename" => {
            let name = req_str(params, "name")?;
            let to = req_str(params, "to")?;
            let updated = shared_values::rename_entry(world, name, to).map_err(refused)?;
            extra.insert("updated_nodes".into(), json!(updated));
        }
        "reorder" => {
            let name = req_str(params, "name")?;
            let idx = params
                .get("index")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::invalid_params("`index` (non-negative integer) is required"))?
                as usize;
            shared_values::reorder_entry(world, name, idx).map_err(refused)?;
        }
        "delete" => {
            let name = req_str(params, "name")?;
            let converted = shared_values::delete_entry(world, name).map_err(refused)?;
            extra.insert("converted_nodes".into(), json!(converted));
        }
        "set_scope" => {
            let scope = parse_scope(params)?
                .ok_or_else(|| RpcError::invalid_params("`scope` (\"project\" or \"level\") is required"))?;
            shared_values::set_scope(world, scope).map_err(refused)?;
        }
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown op `{other}` (use add, set_default, set_meta, rename, reorder, delete, set_scope)"
            )));
        }
    }

    let ed = world.get_resource::<SharedValuesEditor>().ok_or_else(not_open)?;
    let mut out = json!({
        "op": op,
        "key": ed.key(),
        "scope": ed.scope.as_str(),
        "dirty": ed.dirty(),
        "revision": ed.revision,
        "entries": entries_json(ed),
    });
    if let Some(obj) = out.as_object_mut() {
        for (k, v) in extra {
            obj.insert(k, v);
        }
    }
    Ok(out)
}

fn shared_values_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path_override = params.get("path").and_then(Value::as_str);
    let saved = shared_values::save_set(world, path_override).map_err(save_failed)?;
    let ed = world.get_resource::<SharedValuesEditor>().ok_or_else(not_open)?;
    Ok(json!({
        "path": saved.display().to_string(),
        "key": ed.key(),
        "dirty": ed.dirty(),
    }))
}

fn shared_value_refs(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let set_path = if let Some(set_str) = params.get("set").and_then(Value::as_str) {
        resolve_path(world, set_str)
    } else {
        world
            .get_resource::<SharedValuesEditor>()
            .and_then(|e| e.path.clone())
            .ok_or_else(not_open)?
    };
    let entry = params.get("entry").and_then(Value::as_str);
    let refs = shared_values::find_references(world, &set_path, entry);
    let refs_json: Vec<Value> = refs
        .iter()
        .map(shared_values::SharedValueReference::to_json)
        .collect();
    if let Some(mut ed) = world.get_resource_mut::<SharedValuesEditor>() {
        ed.cached_refs = refs;
    }
    Ok(json!({
        "set": set_path.display().to_string(),
        "entry": entry,
        "count": refs_json.len(),
        "references": refs_json,
    }))
}
