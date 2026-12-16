// SPDX-License-Identifier: MPL-2.0
//! The agent twins of named reroutes and the function library (ADR-14967):
//! `editor.matgraph_named_reroutes`, `editor.matgraph_named_reroute`,
//! `editor.matgraph_function_meta`, `editor.matgraph_library` and
//! `editor.matgraph_library_add`.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::agent::{
    code_error, edit_answer, open_editor, param_value, pos_param, refused, required, str_param,
};
use super::function_library::{self as lib, MetaChange, PaletteFilter};
use super::named_reroutes::{self as nr, DeleteMode, WireEnd};
use super::{MatGraphEditor, edit, project_root};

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

/// The reroute ops `editor.matgraph_named_reroute` takes.
const OPS: &str = "declare, convert, add_usage, rename, to_wires, delete, create_declaration, select_usages, go_to_declaration";

/// The methods with their handlers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.matgraph_named_reroutes",
                "matgraph_named_reroutes",
                "The named reroutes of the open graph or function: each declaration with the node it carries and its usages, and the usages whose name no declaration has (unbound; each is a compile error naming it).",
                &[],
                "{ declarations: [{ name, node, input, usages }], unbound: [{ name, usages }] }",
                false,
            ),
            matgraph_named_reroutes as Handler,
        ),
        (
            m(
                "editor.matgraph_named_reroute",
                "matgraph_named_reroute",
                "Edit or navigate named reroutes; every edit is one undo step. op: declare (from, name?, pos?), convert (the wire into to.slot or into output: a declaration of its source plus a usage; name?), add_usage (name, pos?), rename (name, new_name: the declaration and every usage; a name another declaration has, ignoring case, is refused), to_wires (name: rewire every consumer to the source, a plain reroute point where each usage sat, remove the reroute), delete (name, mode: with_usages | to_wires | keep_usages), create_declaration (name, from?, pos?: for unbound usages), select_usages (name: selects exactly its usages), go_to_declaration (node: a usage; selects and frames its declaration). Names are 1-64 characters of A-Z, a-z, 0-9, _.",
                &const {
                    [
                        p("op", "string", true, OPS),
                        p(
                            "name",
                            "string",
                            false,
                            "The reroute name (declare and convert: default from the source node, x, x_2, ...).",
                        ),
                        p("new_name", "string", false, "rename: the new name."),
                        p(
                            "from",
                            "string",
                            false,
                            "declare / create_declaration: the node the declaration carries.",
                        ),
                        p(
                            "to",
                            "string",
                            false,
                            "convert: the node whose input the wire feeds.",
                        ),
                        p("slot", "string", false, "convert: that input."),
                        p(
                            "output",
                            "string",
                            false,
                            "convert: a surface or function output instead of to.slot.",
                        ),
                        p("node", "string", false, "go_to_declaration: the usage node."),
                        p(
                            "mode",
                            "string",
                            false,
                            "delete: with_usages, to_wires or keep_usages.",
                        ),
                        p("pos", "array", false, "Canvas position [x, y] of a new node."),
                    ]
                },
                "{ op, name?, declaration?, usage?, declared?, usages?, renamed?, inputs?, outputs?, removed?, selected?, revision, ok, errors }",
                true,
            ),
            matgraph_named_reroute as Handler,
        ),
        (
            m(
                "editor.matgraph_function_meta",
                "matgraph_function_meta",
                "Read or set the open function's library metadata as one undo step: expose (list it in the add-node search), categories (each trimmed, empty ones dropped, `/` nests: Texturing/Noise), description (the search tooltip), and per input optional with a preview default (an optional input a call leaves unwired compiles with the default; a required one fails naming the input). No params reads. Refused unless a .matfunc.ron is open.",
                &const {
                    [
                        p(
                            "expose",
                            "boolean",
                            false,
                            "List the function in the add-node search.",
                        ),
                        p("categories", "array", false, "Category paths (strings)."),
                        p("description", "string", false, "The description."),
                        p(
                            "inputs",
                            "array",
                            false,
                            "[{ name, optional, default? }]: default is a value shaped like the input's type, or null to clear.",
                        ),
                    ]
                },
                "{ name, expose, categories, description, inputs: [{ name, ty, optional, default }], changed, revision, ok, errors }",
                true,
            ),
            matgraph_function_meta as Handler,
        ),
        (
            m(
                "editor.matgraph_library",
                "matgraph_library",
                "The add-node search's library side: the project's exposed material functions matching query (name, description, category), grouped by category (a function with several categories is in each group; uncategorized last, category \"\"). filter: all | nodes | functions (nodes lists the built-in node kinds instead). refresh rescans the project.",
                &const {
                    [
                        p(
                            "query",
                            "string",
                            false,
                            "Fuzzy search text (default: everything).",
                        ),
                        p("filter", "string", false, "all (default), nodes or functions."),
                        p(
                            "refresh",
                            "boolean",
                            false,
                            "Rescan the project's function files first.",
                        ),
                    ]
                },
                "{ filter, groups: [{ category, functions: [{ name, path, description, categories, inputs: [{ name, optional }], outputs }] }], nodes }",
                false,
            ),
            matgraph_library as Handler,
        ),
        (
            m(
                "editor.matgraph_library_add",
                "matgraph_library_add",
                "Add a call of a library function to the open graph as one undo step: the graph references the function file (reusing a reference to the same file) and a Call node reads its first output.",
                &const {
                    [
                        p(
                            "path",
                            "string",
                            true,
                            "The function file, project-relative, as editor.matgraph_library lists it.",
                        ),
                        p("pos", "array", false, "Canvas position [x, y]."),
                    ]
                },
                "{ node, function, path, revision, ok, errors }",
                true,
            ),
            matgraph_library_add as Handler,
        ),
    ]
}

fn declaration_json(d: &nr::Declaration) -> Value {
    json!({ "name": d.name, "node": d.node, "input": d.input, "usages": d.usages })
}

/// `editor.matgraph_named_reroutes`.
fn matgraph_named_reroutes(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let editor = open_editor(world)?;
    let declarations: Vec<Value> = nr::declarations(&editor.doc)
        .iter()
        .map(declaration_json)
        .collect();
    let unbound: Vec<Value> = nr::unbound_usages(&editor.doc)
        .into_iter()
        .map(|(name, usages)| json!({ "name": name, "usages": usages }))
        .collect();
    Ok(json!({ "declarations": declarations, "unbound": unbound }))
}

fn need<'a>(params: &'a Value, name: &str, op: &str) -> Result<&'a str, RpcError> {
    str_param(params, name)
        .ok_or_else(|| RpcError::invalid_params(format!("op `{op}` needs `{name}` (string)")))
}

/// `editor.matgraph_named_reroute`.
fn matgraph_named_reroute(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = required(params, "op")?.to_string();
    let pos = pos_param(params)?;
    open_editor(world)?;
    let out = match op.as_str() {
        "declare" => {
            let from = need(params, "from", &op)?.to_string();
            let name = str_param(params, "name").map(str::to_string);
            let node = edit(world, "Declare named reroute", None, |doc| {
                nr::declare(doc, &from, name.as_deref(), pos)
            })
            .map_err(refused)?;
            let name = nr::reroute_name(&world.resource::<MatGraphEditor>().doc, &node);
            json!({ "name": name, "declaration": node })
        }
        "convert" => {
            let end = match (str_param(params, "output"), str_param(params, "to")) {
                (Some(output), _) => WireEnd::Output(output.to_string()),
                (None, Some(to)) => WireEnd::Input {
                    to: to.to_string(),
                    slot: need(params, "slot", &op)?.to_string(),
                },
                (None, None) => {
                    return Err(RpcError::invalid_params(
                        "op `convert` needs `to` and `slot`, or `output`",
                    ));
                }
            };
            let name = str_param(params, "name").map(str::to_string);
            let done = edit(world, "Convert to named reroute", None, |doc| {
                nr::convert_wire(doc, &end, name.as_deref())
            })
            .map_err(refused)?;
            json!({ "name": done.name, "declaration": done.declaration, "declared": done.declared, "usage": done.usage })
        }
        "add_usage" => {
            let name = need(params, "name", &op)?.to_string();
            let node = edit(world, "Add named reroute usage", None, |doc| {
                nr::add_usage(doc, &name, pos)
            })
            .map_err(refused)?;
            json!({ "name": name, "usage": node })
        }
        "rename" => {
            let name = need(params, "name", &op)?.to_string();
            let new = need(params, "new_name", &op)?.to_string();
            let renamed = edit(world, "Rename named reroute", None, |doc| {
                nr::rename(doc, &name, &new)
            })
            .map_err(|e| {
                code_error(
                    "matgraph_reroute_name",
                    e,
                    "pick a name no other declaration has, ignoring case",
                )
            })?;
            json!({ "name": new, "renamed": renamed })
        }
        "to_wires" => {
            let name = need(params, "name", &op)?.to_string();
            let done = edit(world, "Convert named reroute to wires", None, |doc| {
                nr::to_wires(doc, &name)
            })
            .map_err(refused)?;
            let inputs: Vec<Value> = done
                .inputs
                .iter()
                .map(|(to, slot)| json!({ "to": to, "slot": slot }))
                .collect();
            json!({ "name": name, "inputs": inputs, "outputs": done.outputs, "removed": done.usages })
        }
        "delete" => {
            let name = need(params, "name", &op)?.to_string();
            let mode = DeleteMode::parse(need(params, "mode", &op)?).map_err(RpcError::invalid_params)?;
            let removed = edit(world, "Delete named reroute", None, |doc| {
                nr::delete_declaration(doc, &name, mode)
            })
            .map_err(refused)?;
            json!({ "name": name, "removed": removed })
        }
        "create_declaration" => {
            let name = need(params, "name", &op)?.to_string();
            let from = str_param(params, "from").map(str::to_string);
            let node = edit(world, "Create named reroute declaration", None, |doc| {
                nr::create_declaration(doc, &name, from.as_deref(), pos)
            })
            .map_err(|e| {
                code_error(
                    "matgraph_reroute_name",
                    e,
                    "editor.matgraph_named_reroutes lists the declared and unbound names",
                )
            })?;
            json!({ "name": name, "declaration": node })
        }
        "select_usages" => {
            let name = need(params, "name", &op)?.to_string();
            let mut editor = world.resource_mut::<MatGraphEditor>();
            if nr::declaration_node(&editor.doc, &name).is_none()
                && nr::usages_of(&editor.doc, &name).is_empty()
            {
                return Err(refused(format!("no named reroute `{name}`")));
            }
            let usages = nr::usages_of(&editor.doc, &name);
            editor.ui.selected = usages.first().cloned();
            editor.ui.multi = usages.iter().cloned().collect();
            json!({ "name": name, "selected": usages })
        }
        "go_to_declaration" => {
            let node = need(params, "node", &op)?.to_string();
            let mut editor = world.resource_mut::<MatGraphEditor>();
            let name = match editor.doc.graph.nodes.get(&node) {
                Some(regia_matgraph::Node::NamedRerouteUse(name)) => name.clone(),
                Some(_) => return Err(refused(format!("`{node}` is not a named reroute usage"))),
                None => return Err(refused(format!("no node `{node}`"))),
            };
            let decl = nr::declaration_node(&editor.doc, &name).ok_or_else(|| {
                code_error(
                    "matgraph_reroute_unbound",
                    format!("the usage `{node}` reads `{name}`, which no declaration has"),
                    "op create_declaration { name } declares it",
                )
            })?;
            editor.ui.multi.clear();
            editor.ui.selected = Some(decl.clone());
            editor.ui.frame_node = Some(decl.clone());
            json!({ "name": name, "declaration": decl, "selected": [decl] })
        }
        other => {
            return Err(RpcError::invalid_params(format!("unknown op `{other}` ({OPS})")));
        }
    };
    let mut out = out;
    out["op"] = json!(op);
    Ok(edit_answer(world, out))
}

fn meta_json(editor: &MatGraphEditor) -> Value {
    let meta = editor.doc.function_meta().cloned().unwrap_or_default();
    let inputs: Vec<Value> = meta
        .inputs
        .iter()
        .map(|i| json!({ "name": i.name, "ty": format!("{:?}", i.ty), "optional": i.optional, "default": i.default }))
        .collect();
    json!({
        "name": meta.name,
        "expose": meta.expose_to_library,
        "categories": lib::parse_categories(&meta.category),
        "description": meta.description,
        "inputs": inputs,
    })
}

/// `editor.matgraph_function_meta`.
fn matgraph_function_meta(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let editor = open_editor(world)?;
    let Some(meta) = editor.doc.function_meta().cloned() else {
        return Err(code_error(
            "matgraph_not_function",
            "the open document is not a material function".into(),
            "open a .matfunc.ron with editor.matgraph_function_open",
        ));
    };
    let mut change = MetaChange::default();
    match params.get("expose") {
        None => {}
        Some(Value::Bool(b)) => change.expose = Some(*b),
        Some(_) => return Err(RpcError::invalid_params("`expose` must be a boolean")),
    }
    if let Some(value) = params.get("categories") {
        let list = value
            .as_array()
            .and_then(|a| {
                a.iter()
                    .map(|v| v.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
            })
            .ok_or_else(|| RpcError::invalid_params("`categories` must be an array of strings"))?;
        change.categories = Some(list);
    }
    if let Some(value) = params.get("description") {
        let text = value
            .as_str()
            .ok_or_else(|| RpcError::invalid_params("`description` must be a string"))?;
        change.description = Some(text.to_string());
    }
    if let Some(value) = params.get("inputs") {
        let list = value.as_array().ok_or_else(|| {
            RpcError::invalid_params("`inputs` must be an array of { name, optional, default? }")
        })?;
        for item in list {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_params("each input needs `name` (string)"))?;
            let declared = meta.inputs.iter().find(|i| i.name == name);
            let optional = match item.get("optional") {
                Some(Value::Bool(b)) => *b,
                None => declared.is_some_and(|i| i.optional),
                Some(_) => return Err(RpcError::invalid_params("`optional` must be a boolean")),
            };
            let default = match item.get("default") {
                None => declared.and_then(|i| i.default),
                Some(Value::Null) => None,
                Some(v) => Some(param_value(v, declared.map(|i| zero_of(i.ty)))?),
            };
            change.inputs.push((name.to_string(), optional, default));
        }
    }
    let changed = change != MetaChange::default();
    if changed {
        edit(world, "Function library metadata", None, |doc| {
            lib::set_meta(doc, &change)
        })
        .map_err(refused)?;
    }
    let mut out = meta_json(world.resource::<MatGraphEditor>());
    out["changed"] = json!(changed);
    Ok(edit_answer(world, out))
}

/// A zero value of `ty`, the shape a bare number or array is read as.
fn zero_of(ty: regia_matgraph::ValueType) -> regia_matgraph::ParamValue {
    use regia_matgraph::{ParamValue as P, ValueType as T};
    match ty {
        T::Float => P::Float(0.0),
        T::Vec2 => P::Vec2([0.0; 2]),
        T::Vec3 => P::Vec3([0.0; 3]),
        T::Vec4 => P::Vec4([0.0; 4]),
    }
}

fn entry_json(e: &lib::LibraryEntry) -> Value {
    let inputs: Vec<Value> = e
        .inputs
        .iter()
        .map(|(name, optional)| json!({ "name": name, "optional": optional }))
        .collect();
    json!({
        "name": e.name,
        "path": e.path,
        "description": e.description,
        "categories": e.categories,
        "inputs": inputs,
        "outputs": e.outputs,
    })
}

/// `editor.matgraph_library`.
fn matgraph_library(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let query = str_param(params, "query").unwrap_or("").to_string();
    let filter = match str_param(params, "filter") {
        Some(name) => PaletteFilter::parse(name).map_err(RpcError::invalid_params)?,
        None => PaletteFilter::All,
    };
    let refresh = params.get("refresh").and_then(Value::as_bool).unwrap_or(false);
    let root = project_root(world);
    let mut editor = open_editor(world)?;
    let groups: Vec<Value> = if filter.functions() {
        let entries = editor.library(root, refresh);
        lib::search(entries, &query)
            .into_iter()
            .map(|g| {
                let functions: Vec<Value> = g.entries.iter().map(|i| entry_json(&entries[*i])).collect();
                json!({ "category": g.category, "functions": functions })
            })
            .collect()
    } else {
        Vec::new()
    };
    let nodes: Vec<&str> = if filter.nodes() {
        super::search::search_kinds(&query, None, editor.doc.function_meta().is_some())
    } else {
        Vec::new()
    };
    Ok(json!({ "filter": filter.name(), "groups": groups, "nodes": nodes }))
}

/// `editor.matgraph_library_add`.
fn matgraph_library_add(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = required(params, "path")?.replace('\\', "/");
    let pos = pos_param(params)?;
    let root = project_root(world);
    let mut editor = open_editor(world)?;
    let entry = editor
        .library(root.clone(), false)
        .iter()
        .find(|e| e.path == path)
        .cloned()
        .or_else(|| {
            editor
                .library(root, true)
                .iter()
                .find(|e| e.path == path)
                .cloned()
        })
        .ok_or_else(|| {
            code_error(
                "matgraph_library_unknown",
                format!("no function file `{path}` in the library"),
                "editor.matgraph_library { functions } lists the paths",
            )
        })?;
    let node = edit(world, "Add library function", None, |doc| {
        lib::add_call(doc, &entry, pos)
    })
    .map_err(refused)?;
    let function = match world.resource::<MatGraphEditor>().doc.graph.nodes.get(&node) {
        Some(regia_matgraph::Node::Call { function, .. }) => function.clone(),
        _ => String::new(),
    };
    Ok(edit_answer(
        world,
        json!({ "node": node, "function": function, "path": path }),
    ))
}
