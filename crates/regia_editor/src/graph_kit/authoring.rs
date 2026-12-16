// SPDX-License-Identifier: MPL-2.0
//! Material placement and logic variable gestures, using existing document operations.

use std::collections::BTreeMap;

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ai::logic::Binding;
use regia_ai::logic_edit::{LogicNodeKind, LogicOp, NodeId};
use regia_ai::state_tree::{Condition, Literal};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::logic_graph_editor::{self as logic, LogicEditor};
use logic::variables::{VarScope, VariableEdit};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;
pub(crate) type Error = (&'static str, String);

fn refused(error: Error) -> RpcError {
    let mut result = RpcError::new(
        INVALID_PARAMS,
        "F0002",
        error.1,
        "see book/agents/graph-authoring.md",
    );
    if let Some(Value::Object(data)) = result.data.as_mut() {
        data.insert("reason".into(), json!(error.0));
    }
    result
}

fn text<'a>(params: &'a Value, name: &str) -> Result<&'a str, RpcError> {
    params
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| refused(("bad_params", format!("{name} must be a string"))))
}

fn point(params: &Value) -> Result<[f32; 2], RpcError> {
    let value: [f32; 2] = serde_json::from_value(params["at"].clone())
        .map_err(|_| refused(("bad_position", "at must be two finite numbers".into())))?;
    if !value.iter().all(|v| v.is_finite()) {
        return Err(refused(("bad_position", "at must be two finite numbers".into())));
    }
    Ok(value)
}

fn open_logic(world: &World) -> Result<&LogicEditor, Error> {
    world
        .get_resource::<LogicEditor>()
        .filter(|e| e.is_open())
        .ok_or((
            "no_graph_open",
            tr!("ed-graph-kit-authoring-no-logic", "No logic graph is open"),
        ))
}

pub(crate) fn variable_node(
    world: &mut World,
    scope: VarScope,
    name: &str,
    write: bool,
    at: [f32; 2],
) -> Result<NodeId, Error> {
    let _span = tracing::info_span!(target: "regia_editor", "logic_variable_node").entered();
    let editor = open_logic(world)?;
    let row = logic::variables::rows(&editor.doc)
        .into_iter()
        .find(|v| v.scope == scope && v.name == name)
        .ok_or((
            "unknown_variable",
            tr!(
                "ed-graph-kit-authoring-unknown-variable",
                "No { $scope } variable { $name }",
                scope = scope.name(),
                name = name
            ),
        ))?;
    if scope == VarScope::World && !name.contains('/') {
        return Err((
            "bad_variable",
            tr!(
                "ed-graph-kit-authoring-board",
                "Choose a variable within a world board"
            ),
        ));
    }
    let key = match scope {
        VarScope::Local => format!("local/{name}"),
        VarScope::Entity => name.into(),
        VarScope::World => format!("world/{name}"),
    };
    let op = if write {
        let value = row
            .default
            .map(Binding::Literal)
            .unwrap_or_else(|| Binding::BbRef(key.clone()));
        LogicOp::AddAction {
            task: "logic::SetBlackboard".into(),
            set: BTreeMap::from([
                ("key".into(), Binding::Literal(Literal::String(key))),
                ("op".into(), Binding::Literal(Literal::String("set".into()))),
                ("value".into(), value),
            ]),
            id: None,
            at: Some(at),
        }
    } else {
        LogicOp::AddCondition {
            condition: Condition::Has(key),
            id: None,
            at: Some(at),
        }
    };
    logic::edit(
        world,
        &tr!("ed-graph-kit-authoring-place-variable", "Place variable node"),
        None,
        &[op],
    )
    .map_err(|e| (e.error.code, e.error.message))?
    .first()
    .copied()
    .ok_or((
        "edit_failed",
        tr!(
            "ed-graph-kit-authoring-not-created",
            "The variable node was not created"
        ),
    ))
}

pub(crate) fn promote_input(
    world: &mut World,
    node: NodeId,
    input: &str,
    name: Option<&str>,
) -> Result<String, Error> {
    let _span = tracing::info_span!(target: "regia_editor", "logic_promote_input").entered();
    let editor = open_logic(world)?;
    let Some(kind) = editor.doc.nodes.get(&node).map(|n| &n.kind) else {
        return Err((
            "unknown_node",
            tr!(
                "ed-graph-kit-authoring-unknown-node",
                "No node { $node }",
                node = node
            ),
        ));
    };
    let LogicNodeKind::Action { set, .. } = kind else {
        return Err((
            "bad_input",
            tr!(
                "ed-graph-kit-authoring-data-only",
                "Only action data inputs can become variables"
            ),
        ));
    };
    let binding = set.get(input).ok_or((
        "bad_input",
        tr!(
            "ed-graph-kit-authoring-unknown-input",
            "No data input { $input }",
            input = input
        ),
    ))?;
    let default = match binding {
        Binding::Literal(value) => value.clone(),
        Binding::BbRef(key) => logic::variables::rows(&editor.doc)
            .into_iter()
            .find(|row| match row.scope {
                VarScope::Local => format!("local/{}", row.name) == *key,
                VarScope::World => row.name.contains('/') && format!("world/{}", row.name) == *key,
                VarScope::Entity => row.name == *key || format!("entity/{}", row.name) == *key,
            })
            .and_then(|row| row.default)
            .ok_or((
                "bad_input",
                tr!(
                    "ed-graph-kit-authoring-no-default",
                    "The referenced variable has no declared default"
                ),
            ))?,
    };
    if editor.doc.locals.len() >= regia_ai::logic::MAX_LOCALS {
        return Err((
            "too_many_locals",
            tr!(
                "ed-graph-kit-authoring-local-limit",
                "The graph has reached its local variable limit"
            ),
        ));
    }
    let base = input.replace('/', "_");
    let base = if base.is_empty() { "value" } else { base.as_str() };
    let name = match name {
        Some(name) if editor.doc.locals.iter().any(|v| v.name == name) => {
            return Err((
                "duplicate_name",
                tr!(
                    "ed-graph-kit-authoring-duplicate-local",
                    "A local named { $name } exists",
                    name = name
                ),
            ));
        }
        Some(name) => name.to_string(),
        None => (0..=editor.doc.locals.len())
            .map(|i| {
                if i == 0 {
                    base.to_string()
                } else {
                    format!("{base}_{i}")
                }
            })
            .find(|n| !editor.doc.locals.iter().any(|v| v.name == *n))
            .ok_or((
                "duplicate_name",
                tr!(
                    "ed-graph-kit-authoring-no-name",
                    "Cannot choose a fresh variable name"
                ),
            ))?,
    };
    let mut ops = logic::variables::ops_for(
        &editor.doc,
        &VariableEdit::Set {
            scope: VarScope::Local,
            name: name.clone(),
            ty: None,
            default: Some(default),
        },
    )?;
    let key = format!("local/{name}");
    ops.push(LogicOp::SetBinding {
        node,
        key: input.into(),
        value: Some(Binding::BbRef(key.clone())),
    });
    logic::edit(
        world,
        &tr!(
            "ed-graph-kit-authoring-promote-input",
            "Promote input to variable"
        ),
        None,
        &ops,
    )
    .map_err(|e| (e.error.code, e.error.message))?;
    Ok(key)
}

fn key_click(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use crate::matgraph_editor::{self as mat, MatGraphEditor};
    let key = params.get("key").map(|_| text(params, "key")).transpose()?;
    let editor = world
        .get_resource::<MatGraphEditor>()
        .filter(|e| e.is_open())
        .ok_or_else(|| refused(("no_graph_open", "no material graph is open".into())))?;
    let mut map = editor.ui.placement_keys.clone();
    if params.get("kind").is_some() {
        if params.get("at").is_some() {
            return Err(refused((
                "bad_params",
                "bind and place are separate requests".into(),
            )));
        }
        map.bind(
            key.ok_or_else(|| refused(("bad_key", "binding needs a key".into())))?,
            text(params, "kind")?,
        )
        .map_err(|code| refused((code, "use one letter and Float, Add, Mul or Sample".into())))?;
        world.resource_mut::<MatGraphEditor>().ui.placement_keys = map.clone();
    }
    let node = if params.get("at").is_some() {
        let at = point(params)?;
        let kind = key
            .and_then(|key| map.kind(key))
            .ok_or_else(|| refused(("unbound_key", "no node is bound to that letter".into())))?;
        let name =
            mat::search_add(world, kind, at, None).map_err(|message| refused(("edit_failed", message)))?;
        let mut editor = world.resource_mut::<MatGraphEditor>();
        editor.ui.selected = Some(name.clone());
        editor.ui.multi.clear();
        editor.ui.search = None;
        Some(name)
    } else {
        None
    };
    Ok(
        json!({"bindings":map.entries().map(|(key,kind)|json!({"key":key.to_string(),"kind":kind})).collect::<Vec<_>>(),"node":node}),
    )
}

fn variable_node_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let scope = VarScope::parse(text(params, "scope")?)
        .ok_or_else(|| refused(("bad_scope", "scope is local, entity or world".into())))?;
    let write = match text(params, "mode")? {
        "read" => false,
        "write" => true,
        _ => return Err(refused(("bad_mode", "mode is read or write".into()))),
    };
    let node = variable_node(world, scope, text(params, "name")?, write, point(params)?).map_err(refused)?;
    Ok(json!({"node":node}))
}

fn promote_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let node = params["node"]
        .as_u64()
        .and_then(|n| NodeId::try_from(n).ok())
        .ok_or_else(|| refused(("bad_params", "node must be a node id".into())))?;
    let name = params.get("name").map(|_| text(params, "name")).transpose()?;
    Ok(json!({"key":promote_input(world,node,text(params,"input")?,name).map_err(refused)?}))
}

fn starter_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let index = match text(params, "event")? {
        "start" => 0,
        "tick" => 1,
        _ => return Err(refused(("bad_event", "event is start or tick".into()))),
    };
    let to = params
        .get("to")
        .map(|value| {
            value
                .as_u64()
                .and_then(|id| NodeId::try_from(id).ok())
                .ok_or_else(|| refused(("bad_params", "to must be a node id".into())))
        })
        .transpose()?;
    let add = params
        .get("add")
        .map(|value| {
            serde_json::from_value::<LogicOp>(value.clone())
                .map_err(|_| refused(("bad_params", "add must be a condition or action operation".into())))
        })
        .transpose()?;
    if to.is_some() && add.is_some() || add.is_none() && params.get("at").is_some() {
        return Err(refused(("bad_params", "choose either to, or add with at".into())));
    }
    let node = if let Some(add) = add {
        logic::starters::use_hint_with_node(world, index, None, Some((add, point(params)?)))
            .map_err(refused)?
    } else {
        logic::starters::use_hint(world, index, to).map_err(refused)?
    };
    let target = world.resource::<LogicEditor>().doc.wires.get(&node).copied();
    Ok(json!({"node":node,"target":target}))
}

const fn p(name: &'static str, kind: &'static str, required: bool, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

pub(crate) fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.matgraph_key_click",
                tool: "editor_matgraph_key_click",
                description: "Inspect session placement bindings; bind one letter to a common node kind; or place its node at canvas coordinates as one global undo command.",
                params: &const {
                    [
                        p("key", "string", false, "One ASCII letter."),
                        p("kind", "string", false, "Rebind: Float, Add, Mul or Sample."),
                        p("at", "array", false, "Place: finite canvas [x,y]; omit kind."),
                    ]
                },
                result: "{ bindings: [{key,kind}], node }",
                mutating: true,
                permission: Permission::EditScene,
            },
            key_click as Handler,
        ),
        (
            MethodSchema {
                name: "editor.logic_variable_node",
                tool: "editor_logic_variable_node",
                description: "Place a variable presence-read condition or assignment action, like a Variables-list drop. One global undo command.",
                params: &const {
                    [
                        p("scope", "string", true, "local, entity or world."),
                        p("name", "string", true, "Variable name; world uses board/key."),
                        p("mode", "string", true, "read or write."),
                        p("at", "array", true, "Finite canvas [x,y]."),
                    ]
                },
                result: "{ node }",
                mutating: true,
                permission: Permission::EditScene,
            },
            variable_node_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.logic_promote_input",
                tool: "editor_logic_promote_input",
                description: "Declare a local from an action data input's value/type and bind that input to it, as one global undo command.",
                params: &const {
                    [
                        p("node", "number", true, "Action node id."),
                        p("input", "string", true, "Named parameter binding."),
                        p(
                            "name",
                            "string",
                            false,
                            "Fresh local name; omitted chooses one from input.",
                        ),
                    ]
                },
                result: "{ key }",
                mutating: true,
                permission: Permission::EditScene,
            },
            promote_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.logic_starter",
                tool: "editor_logic_starter",
                description: "Use a dimmed new-graph event hint as an authored event, one global undo command. Unused hints disappear on save.",
                params: &const {
                    [
                        p("event", "string", true, "start or tick (each fixed step)."),
                        p(
                            "to",
                            "number",
                            false,
                            "Connect to this existing node in the same command.",
                        ),
                        p(
                            "add",
                            "any",
                            false,
                            "Add a condition/action LogicOp in the same command; requires at and excludes to.",
                        ),
                        p(
                            "at",
                            "array",
                            false,
                            "Finite canvas position for the added target node.",
                        ),
                    ]
                },
                result: "{ node, target }",
                mutating: true,
                permission: Permission::EditScene,
            },
            starter_method as Handler,
        ),
    ]
}
