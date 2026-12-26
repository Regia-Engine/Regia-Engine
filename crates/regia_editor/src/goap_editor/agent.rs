// SPDX-License-Identifier: MPL-2.0
//! The GOAP editor's agent-protocol surface: `editor.goap_*` methods that open, inspect, edit, preview
//! and save the document the panel shows (`book/agents/goap-editor.md`).
//!
//! Every mutating method goes through [`super::edit`], so it lands on the editor's undo stack exactly
//! like a panel edit (`editor.undo` reverts it). Errors are `F0002` with `data.reason`: `not_open`,
//! `bad_op`, `invalid_asset` (with `data.code`, the runtime's error code), `unknown_fact`,
//! `save_failed`, `bad_path`, `missing_param`, `open_failed` (with `data.code`) and the document-path
//! rule's `path_outside_project`; a missing file is `F0003`.

use serde_json::{Value, json};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ai::goap_asset::{GoapCondDef, GoapDef, GoapEffectDef};
use regia_ecs::prelude::*;

use super::{
    GoapEditError, GoapEditor, GoapOp, MAX_PREVIEW_NODES, PREVIEW_MAX_NODES, PreviewError, edit,
    is_goap_path, issue, preview, resolve_path, to_canonical,
};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// The most operations one `editor.goap_edit` call may carry.
pub const MAX_OPS: usize = 512;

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

/// Every GOAP-editor method with its handler.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.goap_open",
                "goap_open",
                "Open a .goap.ron in the GOAP editor, or start a new one (create: true).",
                &const {
                    [
                        p(
                            "path",
                            "string",
                            false,
                            "Project-relative or absolute .goap.ron path.",
                        ),
                        p(
                            "create",
                            "boolean",
                            false,
                            "Start a new document from the starter (saved to `path` later).",
                        ),
                    ]
                },
                "{ path, facts, actions, goals, valid, issue, revision, discarded_unsaved }",
                true,
            ),
            goap_open as Handler,
        ),
        (
            m(
                "editor.goap_state",
                "goap_state",
                "The open document: the fact table, the actions with their preconditions and effects (each \
                 with a chip label), the goals with their conditions and weights, the runtime's validation \
                 issue, the selection, and optionally the canonical text.",
                &const {
                    [p(
                        "ron",
                        "boolean",
                        false,
                        "Include the canonical text it would save.",
                    )]
                },
                "{ path, name, dirty, revision, valid, issue, selected_action, selected_goal, pushed, \
                 live: [{ entity, path, action, steps, planning }], facts, actions, goals, ron? }",
                false,
            ),
            goap_state as Handler,
        ),
        (
            m(
                "editor.goap_edit",
                "goap_edit",
                "One undoable edit of the open document: `ops` (set_name, add_fact, remove_fact, rename_fact, \
                 set_fact_kind, add_action, remove_action, move_action, set_action, add_precondition, \
                 remove_precondition, add_effect, remove_effect, add_goal, remove_goal, set_goal, \
                 add_condition, remove_condition, set_weight), applied all or nothing; a batch that makes a \
                 valid document invalid is refused (invalid_asset). `select_action` / `select_goal` pick rows.",
                &const {
                    [
                        p(
                            "ops",
                            "array",
                            false,
                            "The operations, applied in order (at most 512).",
                        ),
                        p(
                            "select_action",
                            "number",
                            false,
                            "Select this action (-1 clears the selection).",
                        ),
                        p(
                            "select_goal",
                            "number",
                            false,
                            "Select this goal (-1 clears the selection).",
                        ),
                        p("label", "string", false, "The undo entry's label."),
                    ]
                },
                "{ revision, valid, issue, selected_action, selected_goal }",
                true,
            ),
            goap_edit_method as Handler,
        ),
        (
            m(
                "editor.goap_preview",
                "goap_preview",
                "Plan from a typed start state with the runtime planner (no cache): `start` maps fact names \
                 to values (true/false or a number for a boolean fact, a whole number for an integer fact; \
                 facts left out are false / 0); `goal` names the goal, or the highest-priority goal the start \
                 does not satisfy is used, as a running agent does.",
                &const {
                    [
                        p("start", "object", false, "Fact name -> value."),
                        p("goal", "string", false, "The goal's name (default: by priority)."),
                        p(
                            "max_nodes",
                            "number",
                            false,
                            "Expansion budget (1..=200000, default 10000).",
                        ),
                    ]
                },
                "{ goal, satisfied, steps: [{ name, cost, leaf }], total_cost, nodes_expanded, error }",
                false,
            ),
            goap_preview_method as Handler,
        ),
        (
            m(
                "editor.goap_save",
                "goap_save",
                "Save the open document as canonical text (to `path`, or where it was opened). An invalid \
                 document is refused (invalid_asset). Running agents on the file replan on the next fixed step \
                 through the asset hot reload.",
                &const { [p("path", "string", false, "Save as this .goap.ron path.")] },
                "{ path }",
                true,
            ),
            goap_save as Handler,
        ),
    ]
}

/// `F0002` with `data.reason`.
fn refused(reason: &str, message: impl Into<String>, hint: &str) -> RpcError {
    let mut error = RpcError::new(INVALID_PARAMS, "F0002", message, hint);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

/// [`refused`] with the runtime's error code in `data.code`.
fn refused_with_code(reason: &str, code: &str, message: impl Into<String>, hint: &str) -> RpcError {
    let mut error = refused(reason, message, hint);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("code".into(), json!(code));
    }
    error
}

fn not_open() -> RpcError {
    refused(
        "not_open",
        "no GOAP document is open",
        "call editor.goap_open { path } or { create: true } first",
    )
}

fn edit_error(e: GoapEditError) -> RpcError {
    match e.reason {
        "not_open" => not_open(),
        "invalid_asset" => refused_with_code(
            "invalid_asset",
            e.code.as_deref().unwrap_or(""),
            e.message,
            "nothing was changed; the runtime would refuse the result (data.code is its error)",
        ),
        _ => refused(
            e.reason,
            match e.op_index {
                Some(i) => format!("op {i}: {}", e.message),
                None => e.message,
            },
            "nothing was changed; see book/agents/goap-editor.md for the ops",
        ),
    }
}

fn require_open(world: &World) -> Result<(), RpcError> {
    if world
        .get_resource::<GoapEditor>()
        .is_some_and(GoapEditor::is_open)
    {
        Ok(())
    } else {
        Err(not_open())
    }
}

/// A `.goap.ron` path (project-relative or absolute) confined by the editor's one document-path rule
/// (ADR-7388).
fn request_path(world: &World, path: &str) -> Result<std::path::PathBuf, RpcError> {
    if !is_goap_path(path) {
        return Err(refused(
            "bad_path",
            "`path` must name a `.goap.ron` file",
            "use a path like assets/ai/woodcutter.goap.ron",
        ));
    }
    let resolved = resolve_path(world, path);
    crate::agent_ext::document_request_path(world, "path", &resolved.to_string_lossy())
}

fn f(v: f32) -> Value {
    // JSON has no NaN or infinity; an invalid document may hold one.
    if v.is_finite() {
        json!(v)
    } else {
        json!(v.to_string())
    }
}

/// The issue as JSON (`null` for a valid document).
fn issue_json(doc: &GoapDef) -> (bool, Value) {
    match issue(doc) {
        None => (true, Value::Null),
        Some(issue) => (
            false,
            json!({
                "code": issue.code,
                "message": issue.message,
                "section": issue.section,
                "index": issue.index,
            }),
        ),
    }
}

fn cond_json(cond: &GoapCondDef) -> Value {
    match cond {
        GoapCondDef::Is(fact, value) => json!({ "fact": fact, "value": value, "label": cond.label() }),
        GoapCondDef::Int(fact, cmp, value) => {
            json!({ "fact": fact, "cmp": cmp.name(), "value": value, "label": cond.label() })
        }
    }
}

fn effect_json(effect: &GoapEffectDef) -> Value {
    let label = effect.label();
    match effect {
        GoapEffectDef::Set(fact, value) => json!({ "fact": fact, "value": value, "label": label }),
        GoapEffectDef::SetInt(fact, value) => {
            json!({ "fact": fact, "value": value, "add": false, "label": label })
        }
        GoapEffectDef::Add(fact, delta) => {
            json!({ "fact": fact, "value": delta, "add": true, "label": label })
        }
    }
}

/// The document's lists as JSON.
pub(crate) fn doc_json(doc: &GoapDef) -> (Value, Value, Value) {
    let facts = doc
        .facts
        .iter()
        .map(|fact| json!({ "name": fact.name, "kind": fact.kind.name() }))
        .collect::<Vec<_>>();
    let actions = doc
        .actions
        .iter()
        .enumerate()
        .map(|(i, a)| {
            json!({
                "index": i,
                "name": a.name,
                "cost": f(a.cost),
                "leaf": a.leaf,
                "requires": a.requires.iter().map(cond_json).collect::<Vec<_>>(),
                "effects": a.effects.iter().map(effect_json).collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>();
    let goals = doc
        .goals
        .iter()
        .enumerate()
        .map(|(i, g)| {
            json!({
                "index": i,
                "name": g.name,
                "priority": f(g.priority),
                "conditions": g.conditions.iter().map(cond_json).collect::<Vec<_>>(),
                "weights": g.weights.iter().map(|(k, w)| (k.clone(), f(*w))).collect::<serde_json::Map<_, _>>(),
            })
        })
        .collect::<Vec<_>>();
    (json!(facts), json!(actions), json!(goals))
}

fn goap_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let create = params.get("create").and_then(Value::as_bool).unwrap_or(false);
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .map(|p| request_path(world, p))
        .transpose()?;
    let mut editor = world.get_resource_or_insert_with(GoapEditor::default);
    let unsaved = editor.has_unsaved_work();
    if create {
        editor.new_document(path);
    } else {
        let path = path.ok_or_else(|| {
            refused(
                "missing_param",
                "`path` is required unless `create: true`",
                "pass a .goap.ron path",
            )
        })?;
        if !path.is_file() {
            return Err(RpcError::not_found(
                format!("no file {}", path.display()),
                "check the path (project-relative or absolute)",
            ));
        }
        editor.open(&path).map_err(|(code, message)| {
            refused_with_code(
                "open_failed",
                &code,
                message,
                "the file is not a readable .goap.ron (data.code is the runtime's error)",
            )
        })?;
    }
    let Some(doc) = editor.doc.as_ref() else {
        return Err(not_open());
    };
    let (valid, issue) = issue_json(doc);
    Ok(json!({
        "path": editor.path.as_ref().map(|p| p.display().to_string()),
        "facts": doc.facts.len(),
        "actions": doc.actions.len(),
        "goals": doc.goals.len(),
        "valid": valid,
        "issue": issue,
        "revision": editor.revision,
        "discarded_unsaved": unsaved,
    }))
}

fn goap_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let editor = world.resource::<GoapEditor>();
    let Some(doc) = editor.doc.as_ref() else {
        return Err(not_open());
    };
    let (valid, issue) = issue_json(doc);
    let (facts, actions, goals) = doc_json(doc);
    let mut out = json!({
        "path": editor.path.as_ref().map(|p| p.display().to_string()),
        "name": doc.name,
        "dirty": editor.dirty(),
        "revision": editor.revision,
        "valid": valid,
        "issue": issue,
        "selected_action": editor.selected_action,
        "selected_goal": editor.selected_goal,
        "pushed": editor.pushed,
        "live": editor.live.iter().map(|row| json!({
            "entity": row.entity,
            "path": row.path,
            "action": row.action,
            "steps": row.steps,
            "planning": row.planning,
        })).collect::<Vec<_>>(),
        "facts": facts,
        "actions": actions,
        "goals": goals,
    });
    if params.get("ron").and_then(Value::as_bool).unwrap_or(false) {
        out["ron"] = to_canonical(doc).map_or(Value::Null, |t| json!(t));
    }
    Ok(out)
}

/// Reads a selection parameter: `Some(None)` clears, `Some(Some(i))` selects row `i` of `count`.
fn selection(params: &Value, key: &str, count: usize) -> Result<Option<Option<usize>>, RpcError> {
    let Some(s) = params.get(key).and_then(Value::as_i64) else {
        return Ok(None);
    };
    match usize::try_from(s) {
        Ok(n) if n < count => Ok(Some(Some(n))),
        Ok(_) => Err(refused(
            "bad_op",
            format!("`{key}`: row {s} does not exist"),
            "see editor.goap_state",
        )),
        Err(_) => Ok(Some(None)),
    }
}

fn goap_edit_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let mut ops = Vec::new();
    if let Some(list) = params.get("ops") {
        let list = list.as_array().ok_or_else(|| {
            refused(
                "bad_op",
                "`ops` must be an array",
                "see book/agents/goap-editor.md",
            )
        })?;
        if list.len() > MAX_OPS {
            return Err(refused(
                "bad_op",
                format!("at most {MAX_OPS} operations"),
                "split the edit",
            ));
        }
        for (i, op) in list.iter().enumerate() {
            ops.push(
                serde_json::from_value::<GoapOp>(op.clone()).map_err(|e| {
                    refused("bad_op", format!("op {i}: {e}"), "see book/agents/goap-editor.md")
                })?,
            );
        }
    }
    let has_select = params.get("select_action").is_some() || params.get("select_goal").is_some();
    if ops.is_empty() && !has_select {
        return Err(refused(
            "missing_param",
            "pass `ops`, `select_action` or `select_goal`",
            "see book/agents/goap-editor.md",
        ));
    }
    let label = params
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("edit")
        .to_string();
    if !ops.is_empty() {
        edit(world, &label, None, &ops).map_err(edit_error)?;
    }
    let mut editor = world.resource_mut::<GoapEditor>();
    let (actions, goals) = editor
        .doc
        .as_ref()
        .map_or((0, 0), |d| (d.actions.len(), d.goals.len()));
    if let Some(s) = selection(params, "select_action", actions)? {
        editor.selected_action = s;
    }
    if let Some(s) = selection(params, "select_goal", goals)? {
        editor.selected_goal = s;
    }
    let Some(doc) = editor.doc.as_ref() else {
        return Err(not_open());
    };
    let (valid, issue) = issue_json(doc);
    Ok(json!({
        "revision": editor.revision,
        "valid": valid,
        "issue": issue,
        "selected_action": editor.selected_action,
        "selected_goal": editor.selected_goal,
    }))
}

/// The `start` object as (fact, value) pairs: `true`/`false` read as 1/0.
fn start_values(params: &Value) -> Result<Vec<(String, i64)>, RpcError> {
    let Some(start) = params.get("start") else {
        return Ok(Vec::new());
    };
    let start = start.as_object().ok_or_else(|| {
        refused(
            "bad_op",
            "`start` must be an object of fact name -> value",
            "pass start: { \"has_axe\": true, \"wood\": 2 }",
        )
    })?;
    start
        .iter()
        .map(|(name, value)| {
            let v = match value {
                Value::Bool(b) => Some(i64::from(*b)),
                Value::Number(n) => n.as_i64(),
                _ => None,
            };
            v.map(|v| (name.clone(), v)).ok_or_else(|| {
                refused(
                    "bad_op",
                    format!("`start.{name}` must be true, false or a whole number"),
                    "pass start: { \"has_axe\": true, \"wood\": 2 }",
                )
            })
        })
        .collect()
}

/// The preview as JSON.
pub(crate) fn preview_json(preview: &super::GoapPreview) -> Value {
    json!({
        "goal": preview.goal,
        "satisfied": preview.satisfied,
        "steps": preview.steps.iter().map(|s| json!({ "name": s.name, "cost": f(s.cost), "leaf": s.leaf })).collect::<Vec<_>>(),
        "total_cost": f(preview.total_cost),
        "nodes_expanded": preview.nodes_expanded,
        "error": preview.error,
    })
}

fn goap_preview_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let start = start_values(params)?;
    let goal = params.get("goal").and_then(Value::as_str);
    let max_nodes = match params.get("max_nodes") {
        None | Some(Value::Null) => PREVIEW_MAX_NODES,
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=MAX_PREVIEW_NODES).contains(n))
            .ok_or_else(|| {
                refused(
                    "bad_op",
                    "`max_nodes` must be a whole number from 1 to 200000",
                    "pass max_nodes: 10000",
                )
            })?,
    };
    let editor = world.resource::<GoapEditor>();
    let Some(doc) = editor.doc.as_ref() else {
        return Err(not_open());
    };
    let answer = preview(doc, &start, goal, max_nodes).map_err(|e: PreviewError| match e.code {
        Some(code) => refused_with_code(
            e.reason,
            &code,
            e.message,
            "fix the issue editor.goap_state reports, then preview",
        ),
        None => refused(
            e.reason,
            e.message,
            "see editor.goap_state for the facts and goals",
        ),
    })?;
    Ok(preview_json(&answer))
}

fn goap_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .map(|p| request_path(world, p))
        .transpose()?;
    let mut editor = world.resource_mut::<GoapEditor>();
    let saved = editor
        .save(path.as_deref())
        .map_err(|(reason, message)| match reason {
            "invalid_asset" => {
                let code = message.split(':').next().unwrap_or("").to_string();
                refused_with_code(
                    "invalid_asset",
                    &code,
                    message,
                    "fix the issue editor.goap_state reports, then save",
                )
            }
            "not_open" => not_open(),
            _ => refused("save_failed", message, "pass a writable .goap.ron path"),
        })?;
    Ok(json!({ "path": saved.display().to_string() }))
}
