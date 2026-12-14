// SPDX-License-Identifier: MPL-2.0
//! Agent methods for the Logic Graph's binding pickers (LOG-11) and New handler (COD-03),
//! ADR-13127: `editor.logic_binding_catalog` answers what the pickers offer, and
//! `editor.logic_new_handler` does what an action's New handler button does.

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ai::logic_edit::{LogicGraphDoc, LogicNodeKind, NodeId};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::LogicEditor;
use super::bindings::{self, LogicBindingCatalog, ParamKind};
use super::handlers::{self, HandlerRequest};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// `F0002` with `data.reason`, as the other logic methods answer.
fn refused(reason: &str, message: impl Into<String>, hint: &str) -> RpcError {
    let mut error = RpcError::new(INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

const CATALOG_PARAMS: [ParamSchema; 2] = [
    ParamSchema {
        name: "refresh",
        kind: "boolean",
        required: false,
        description: "Rescan the game crate and the project's logic graphs first (the inspector's Rescan code button). \
                      Without it the catalog is built once, on first use.",
    },
    ParamSchema {
        name: "node",
        kind: "number",
        required: false,
        description: "An action node of the open graph: the answer adds its task's known parameters (`params`) and \
                      the keys it sets now (`set`).",
    },
];

const HANDLER_PARAMS: [ParamSchema; 4] = [
    ParamSchema {
        name: "node",
        kind: "number",
        required: true,
        description: "The action node whose task becomes the new handler.",
    },
    ParamSchema {
        name: "name",
        kind: "string",
        required: true,
        description: "The handler's type name: a capital letter, then letters, digits or `_` (`OpenDoor`).",
    },
    ParamSchema {
        name: "open",
        kind: "boolean",
        required: false,
        description: "Open the external code editor at the stub's body, as the button does (default false).",
    },
    ParamSchema {
        name: "dry_run",
        kind: "boolean",
        required: false,
        description: "Answer the task path, file and text that would be written; write nothing and leave the graph \
                      unchanged.",
    },
];

/// `editor.logic_binding_catalog` and `editor.logic_new_handler`.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.logic_binding_catalog",
                tool: "logic_binding_catalog",
                description: "What the Logic Graph inspector's binding pickers offer: every task path an action may \
                              name (built-in, integration, engine, the task registry and the game crate's code), the \
                              event names (the project's logic graphs and the game code's inbox pushes), the open \
                              graph's variables with their types, and with `node` the parameters its task takes. \
                              `authoritative` is true once a game crate was found: an action naming a task outside \
                              `tasks` is then an `unknown_task` error in editor.logic_state's issues and the Problems panel.",
                params: &CATALOG_PARAMS,
                result: "{ tasks: [{ path, source, file?, line? }], events, variables: [{ key, type, scope }], \
                         game_crate: { name, dir }|null, authoritative, files_scanned, revision, \
                         node?, task?, params?: [{ name, kind, required, choices? }], set? }",
                mutating: false,
                permission: Permission::Read,
            },
            catalog_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.logic_new_handler",
                tool: "logic_new_handler",
                description: "New handler on an action node: writes a logic task stub named `name` into the game crate \
                              (`game/src/logic_handlers.rs`, registered above its `// REGIA:LOGIC_HANDLERS` marker; the \
                              module is added to the crate root on first use), sets the action's task to it (one undo \
                              step; undo leaves the written code) and with `open: true` starts the external code \
                              editor at the stub's body. `wired` says whether the game calls \
                              `logic_handlers::register` yet.",
                params: &HANDLER_PARAMS,
                result: "{ task, path, line, created_file, module_added, wired, dry_run, opened, command?, open_error?, text }",
                mutating: true,
                permission: Permission::EditScene,
            },
            new_handler_method as Handler,
        ),
    ]
}

fn opt_node(params: &Value) -> Result<Option<NodeId>, RpcError> {
    match params.get("node") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| NodeId::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                refused(
                    "bad_value",
                    "`node` must be a node id",
                    "take `id` from editor.logic_read",
                )
            }),
    }
}

fn catalog_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let refresh = crate::data_panels::opt_bool(params, "refresh")?.unwrap_or(false);
    let node = opt_node(params)?;
    let doc = world
        .get_resource::<LogicEditor>()
        .map_or_else(LogicGraphDoc::new, |e| e.doc.clone());
    let action = match node {
        None => None,
        Some(id) => match doc.nodes.get(&id).map(|n| &n.kind) {
            None => {
                return Err(refused(
                    "unknown_node",
                    format!("no node {id}"),
                    "take `id` from editor.logic_read",
                ));
            }
            Some(LogicNodeKind::Action { task, set }) => {
                Some((id, task.clone(), set.keys().cloned().collect::<Vec<_>>()))
            }
            Some(kind) => {
                return Err(refused(
                    "not_an_action",
                    format!(
                        "node {id} is a {} node; parameters belong to actions",
                        kind.name()
                    ),
                    "pass an action node",
                ));
            }
        },
    };
    if refresh {
        bindings::refresh(world);
    } else {
        bindings::ensure(world);
    }
    let root = crate::agent_ext::agent_root(world);
    let Some(catalog) = world.get_resource::<LogicBindingCatalog>() else {
        return Err(RpcError::internal("the binding catalog was not built"));
    };
    let rel = |p: &std::path::Path| p.strip_prefix(&root).unwrap_or(p).display().to_string();
    let mut tasks: Vec<_> = catalog.tasks.values().collect();
    tasks.sort_by(|a, b| (a.source, &a.path).cmp(&(b.source, &b.path)));
    let tasks: Vec<Value> = tasks
        .into_iter()
        .map(|t| {
            let mut row = json!({ "path": t.path, "source": t.source.name() });
            if let Some(file) = &t.file {
                row["file"] = json!(rel(file));
            }
            if let Some(line) = t.line {
                row["line"] = json!(line);
            }
            row
        })
        .collect();
    let variables: Vec<Value> = bindings::variables(&doc)
        .iter()
        .map(|v| json!({ "key": v.key, "type": v.ty.map(|t| t.name()), "scope": v.scope.name() }))
        .collect();
    let mut out = json!({
        "tasks": tasks,
        "events": bindings::event_names(Some(catalog), &doc),
        "variables": variables,
        "game_crate": catalog.game_crate.as_ref().map(|g| json!({ "name": g.name, "dir": rel(&g.dir) })),
        "authoritative": catalog.authoritative(),
        "files_scanned": catalog.files_scanned,
        "revision": catalog.revision,
    });
    if let Some((id, task, set)) = action {
        let params: Vec<Value> = bindings::task_params(&task)
            .iter()
            .map(|p| {
                let mut row = json!({ "name": p.name, "kind": p.kind.name(), "required": p.required });
                if let ParamKind::Choice(words) = p.kind {
                    row["choices"] = json!(words);
                }
                row
            })
            .collect();
        out["node"] = json!(id);
        out["task"] = json!(task);
        out["params"] = json!(params);
        out["set"] = json!(set);
    }
    Ok(out)
}

fn new_handler_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let node = opt_node(params)?.ok_or_else(|| {
        refused(
            "missing_param",
            "`node` is required",
            "pass the action node's id, e.g. { \"node\": 3, \"name\": \"OpenDoor\" }",
        )
    })?;
    let name = match params.get("name") {
        Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
        None | Some(Value::Null) => {
            return Err(refused(
                "missing_param",
                "`name` is required",
                "pass a type name, e.g. { \"name\": \"OpenDoor\" }",
            ));
        }
        Some(_) => {
            return Err(refused(
                "bad_value",
                "`name` must be a non-empty string",
                "pass a type name, e.g. { \"name\": \"OpenDoor\" }",
            ));
        }
    };
    let open = crate::data_panels::opt_bool(params, "open")?.unwrap_or(false);
    let dry_run = crate::data_panels::opt_bool(params, "dry_run")?.unwrap_or(false);
    let request = HandlerRequest {
        node,
        name,
        open,
        dry_run,
    };
    let outcome = handlers::new_handler(world, &request).map_err(|(reason, message)| {
        let hint = match reason {
            "bad_name" => "use a Rust type name such as OpenDoor",
            "unknown_node" | "not_an_action" => "pass an action node's id from editor.logic_read",
            "no_game_crate" => "create the project from a template with a game crate (game/Cargo.toml)",
            "handler_exists" => "pick another name, or set the action's task to the existing path",
            _ => "check the project's game/src directory is writable",
        };
        refused(reason, message, hint)
    })?;
    let root = crate::agent_ext::agent_root(world);
    let path = outcome.path.strip_prefix(&root).unwrap_or(&outcome.path);
    let mut out = json!({
        "task": outcome.task,
        "path": path.display().to_string(),
        "line": outcome.line,
        "created_file": outcome.created_file,
        "module_added": outcome.module_added,
        "wired": outcome.wired,
        "dry_run": dry_run,
        "opened": outcome.opened,
        "text": outcome.text,
    });
    if let Some(command) = &outcome.command {
        out["command"] = json!(command);
    }
    if let Some(error) = &outcome.open_error {
        out["open_error"] = json!(error);
    }
    Ok(out)
}
