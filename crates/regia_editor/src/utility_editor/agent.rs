// SPDX-License-Identifier: MPL-2.0
//! The utility editor's agent-protocol surface: `editor.utility_*` methods that open, inspect, edit
//! and save the document the panel shows (`book/agents/utility-editor.md`).
//!
//! Every mutating method goes through [`super::edit`], so it lands on the editor's undo stack exactly
//! like a panel edit (`editor.undo` reverts it). Errors are `F0002` with `data.reason`: `not_open`,
//! `bad_op`, `invalid_asset` (with `data.code`, the runtime's error code), `save_failed`, `bad_path`,
//! `missing_param`, `open_failed` (with `data.code`) and the document-path rule's
//! `path_outside_project`.

use serde_json::{Value, json};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;

use super::{
    DET_CURVE_KINDS, MAX_PLOT_SAMPLES, SaveOptions, UTILITY_CURVE_KINDS, UtilityDoc, UtilityEditError,
    UtilityEditor, UtilityKind, UtilityOp, curve_samples, edit, preview, preview_inputs, resolve_path,
    save_document,
};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// The most operations one `editor.utility_edit` call may carry.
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

/// Every utility-editor method with its handler.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.utility_open",
                "utility_open",
                "Open a .utility.ron or .detutility.ron in the Utility AI editor, or start a new one \
                 (create: true; the kind comes from the path's suffix or `kind`).",
                &const {
                    [
                        p(
                            "path",
                            "string",
                            false,
                            "Project-relative or absolute .utility.ron or .detutility.ron path.",
                        ),
                        p(
                            "create",
                            "boolean",
                            false,
                            "Start a new document from the starter (saved to `path` later).",
                        ),
                        p(
                            "kind",
                            "string",
                            false,
                            "utility or det_utility, for create without a path (default utility).",
                        ),
                    ]
                },
                "{ path, kind, options, valid, issue, revision, discarded_unsaved, unknown_fields }",
                true,
            ),
            utility_open as Handler,
        ),
        (
            m(
                "editor.utility_state",
                "utility_state",
                "The open document: options with their considerations (input, curve kind and parameters, \
                 weight, multiplier), the runtime's validation issue, the selection, the live decision while \
                 the game plays, and optionally curve samples, a preview for given inputs and the text.",
                &const {
                    [
                        p(
                            "samples",
                            "number",
                            false,
                            "Sample every curve at this many x over 0..1 (2..=1025): `plot` per consideration.",
                        ),
                        p(
                            "preview",
                            "object",
                            false,
                            "Input name -> raw value: the runtime's scores and winner for those inputs.",
                        ),
                        p(
                            "ron",
                            "boolean",
                            false,
                            "Include the canonical text it would save.",
                        ),
                    ]
                },
                "{ path, kind, dirty, revision, valid, issue, selected, options, inputs?, selection?, seed?, \
                 description, curve_kinds, agents, live, catalogue_live, piecewise_controls, pushed, \
                 disk_changed, disk_conflict, unknown_fields, preview?, ron? }",
                false,
            ),
            utility_state as Handler,
        ),
        (
            m(
                "editor.utility_edit",
                "utility_edit",
                "One undoable edit of the open document: `ops` (add_option, remove_option, move_option, \
                 set_option, add_consideration, remove_consideration, move_consideration, set_consideration, \
                 set_curve, set_selection, set_seed, set_description, add_input, remove_input, rename_input), \
                 applied all or nothing; a batch that makes a valid document invalid is refused \
                 (invalid_asset). `select` picks an option.",
                &const {
                    [
                        p(
                            "ops",
                            "array",
                            false,
                            "The operations, applied in order (at most 512).",
                        ),
                        p(
                            "select",
                            "number",
                            false,
                            "Select this option (-1 clears the selection).",
                        ),
                        p("label", "string", false, "The undo entry's label."),
                    ]
                },
                "{ revision, valid, issue, selected }",
                true,
            ),
            utility_edit_method as Handler,
        ),
        (
            m(
                "editor.utility_save",
                "utility_save",
                "Save the open document (to `path`, or where it was opened). An unchanged document keeps \
                 the file's bytes; an edited one writes canonical text. An invalid document is refused \
                 (invalid_asset); a file that changed on disk since it was opened or saved is refused \
                 (disk_changed: reopen it with editor.utility_open, pass overwrite: true to keep yours, or \
                 save as another path); an edit of a .utility.ron with fields the format does not know is \
                 refused (unknown_field) unless drop_unknown_fields. The save is undoable (editor.undo puts \
                 the previous file bytes back). A saved .utility.ron reaches running agents while the game \
                 plays.",
                &const {
                    [
                        p("path", "string", false, "Save as this path (same kind)."),
                        p(
                            "overwrite",
                            "boolean",
                            false,
                            "Keep mine: write even though the file changed on disk (default false).",
                        ),
                        p(
                            "drop_unknown_fields",
                            "boolean",
                            false,
                            "Rewrite a .utility.ron whose unknown fields (unknown_fields) are then dropped.",
                        ),
                    ]
                },
                "{ path, kind, wrote }",
                true,
            ),
            utility_save as Handler,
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
        "no utility document is open",
        "call editor.utility_open { path } or { create: true } first",
    )
}

fn edit_error(e: UtilityEditError) -> RpcError {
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
            "nothing was changed; see book/agents/utility-editor.md for the ops",
        ),
    }
}

fn require_open(world: &World) -> Result<(), RpcError> {
    if world
        .get_resource::<UtilityEditor>()
        .is_some_and(UtilityEditor::is_open)
    {
        Ok(())
    } else {
        Err(not_open())
    }
}

/// A `.utility.ron` or `.detutility.ron` path (project-relative or absolute) confined by the editor's
/// one document-path rule (ADR-7388).
fn request_path(world: &World, path: &str) -> Result<std::path::PathBuf, RpcError> {
    if UtilityKind::of_path(path).is_none() {
        return Err(refused(
            "bad_path",
            "`path` must name a `.utility.ron` or `.detutility.ron` file",
            "use a path like assets/ai/guard.utility.ron",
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
fn issue_json(doc: &UtilityDoc) -> (bool, Value) {
    match doc.issue() {
        None => (true, Value::Null),
        Some(issue) => (
            false,
            json!({
                "code": issue.code,
                "message": issue.message,
                "option": issue.option,
                "consideration": issue.consideration,
            }),
        ),
    }
}

/// Every option of `doc` with its considerations; `samples` adds each curve's `plot`.
pub(crate) fn options_json(doc: &UtilityDoc, samples: Option<usize>) -> Value {
    let plot = |o: usize, c: usize| -> Value {
        match (samples, doc.curve(o, c)) {
            (Some(n), Some(curve)) => json!(
                curve_samples(curve, n)
                    .into_iter()
                    .map(|[x, y]| json!([f(x), f(y)]))
                    .collect::<Vec<_>>()
            ),
            _ => Value::Null,
        }
    };
    let list: Vec<Value> = match doc {
        UtilityDoc::Utility(def) => def
            .actions
            .iter()
            .enumerate()
            .map(|(o, a)| {
                json!({
                    "index": o,
                    "name": a.name,
                    "weight": f(a.weight),
                    "cooldown": f(a.cooldown),
                    "momentum": f(a.momentum),
                    "considerations": a.considerations.iter().enumerate().map(|(c, k)| {
                        let mut row = json!({
                            "index": c,
                            "input": k.key,
                            "min": f(k.min),
                            "max": f(k.max),
                            "curve": {
                                "kind": super::CurveRef::Utility(&k.curve).kind_name(),
                                "slope": f(k.curve.slope),
                                "exponent": f(k.curve.exponent),
                                "x_shift": f(k.curve.x_shift),
                                "y_shift": f(k.curve.y_shift),
                                "points": k.curve.points.iter().map(|q| json!([f(q.x), f(q.y)])).collect::<Vec<_>>(),
                            },
                        });
                        if samples.is_some() {
                            row["plot"] = plot(o, c);
                        }
                        row
                    }).collect::<Vec<_>>(),
                })
            })
            .collect(),
        UtilityDoc::DetUtility(file) => file
            .options
            .iter()
            .enumerate()
            .map(|(o, opt)| {
                json!({
                    "index": o,
                    "name": opt.name,
                    "min_score": f(opt.min_score),
                    "considerations": opt.considerations.iter().enumerate().map(|(c, k)| {
                        let mut row = json!({
                            "index": c,
                            "input": k.input,
                            "weight": f(k.weight),
                            "multiplier": k.multiplier,
                            "curve": {
                                "kind": super::CurveRef::DetUtility(k.curve).kind_name(),
                                "m": f(k.curve.m),
                                "k": f(k.curve.k),
                                "b": f(k.curve.b),
                                "c": f(k.curve.c),
                            },
                        });
                        if samples.is_some() {
                            row["plot"] = plot(o, c);
                        }
                        row
                    }).collect::<Vec<_>>(),
                })
            })
            .collect(),
    };
    json!(list)
}

fn utility_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let create = params.get("create").and_then(Value::as_bool).unwrap_or(false);
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .map(|p| request_path(world, p))
        .transpose()?;
    let kind_param = match params.get("kind").and_then(Value::as_str) {
        Some(name) => Some(UtilityKind::parse(name).ok_or_else(|| {
            refused(
                "bad_op",
                format!("unknown kind `{name}`"),
                "kind is utility or det_utility",
            )
        })?),
        None => None,
    };
    let mut editor = world.get_resource_or_insert_with(UtilityEditor::default);
    let unsaved = editor.has_unsaved_work();
    if create {
        let from_path = path
            .as_ref()
            .and_then(|p| UtilityKind::of_path(&p.to_string_lossy()));
        if let (Some(a), Some(b)) = (from_path, kind_param)
            && a != b
        {
            return Err(refused(
                "bad_path",
                format!("`kind` {} does not match the path's suffix", b.name()),
                "drop `kind`, or use the matching suffix",
            ));
        }
        let kind = from_path.or(kind_param).unwrap_or(UtilityKind::Utility);
        editor.new_document(kind, path);
    } else {
        let path = path.ok_or_else(|| {
            refused(
                "missing_param",
                "`path` is required unless `create: true`",
                "pass a .utility.ron or .detutility.ron path",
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
                "the file is not a readable utility file (data.code is the runtime's error)",
            )
        })?;
    }
    let Some(doc) = editor.doc.as_ref() else {
        return Err(not_open());
    };
    let (valid, issue) = issue_json(doc);
    Ok(json!({
        "path": editor.path.as_ref().map(|p| p.display().to_string()),
        "kind": doc.kind().name(),
        "options": doc.option_count(),
        "valid": valid,
        "issue": issue,
        "revision": editor.revision,
        "discarded_unsaved": unsaved,
        "unknown_fields": editor.unknown_fields(),
    }))
}

fn live_json(editor: &UtilityEditor) -> Value {
    let to_json = |r: &regia_ai::DecisionReport| serde_json::to_value(r).unwrap_or(Value::Null);
    editor.live.as_ref().map_or(Value::Null, |l| {
        json!({
            "entity": l.entity,
            "path": l.path,
            "current_action": l.current_action,
            "decisions": l.decisions,
            "tick": l.tick,
            "now": f(l.now),
            "matches_document": l.matches_document,
            "last_decision": l.last_decision.as_ref().map(to_json),
            "explain": l.explain.as_ref().map(to_json),
        })
    })
}

fn utility_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let samples = match params.get("samples") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| (2..=MAX_PLOT_SAMPLES).contains(n))
                .ok_or_else(|| {
                    refused(
                        "bad_op",
                        "`samples` must be a whole number from 2 to 1025",
                        "pass samples: 65",
                    )
                })?;
            Some(n)
        }
    };
    let editor = world.resource::<UtilityEditor>();
    let Some(doc) = editor.doc.as_ref() else {
        return Err(not_open());
    };
    let (valid, issue) = issue_json(doc);
    let mut out = json!({
        "path": editor.path.as_ref().map(|p| p.display().to_string()),
        "kind": doc.kind().name(),
        "dirty": editor.dirty(),
        "revision": editor.revision,
        "valid": valid,
        "issue": issue,
        "selected": editor.selected,
        "options": options_json(doc, samples),
        "agents": editor.agents,
        "live": live_json(editor),
        "pushed": editor.pushed,
        "disk_changed": editor.disk_changed(),
        "disk_conflict": editor.disk_conflict(),
        "unknown_fields": editor.unknown_fields(),
    });
    match doc {
        UtilityDoc::Utility(def) => {
            out["description"] = json!(def.description);
            out["seed"] = json!(def.seed);
            out["selection"] = match def.selection {
                regia_ai::SelectionMode::Best => json!({ "mode": "best" }),
                regia_ai::SelectionMode::WeightedRandom { top_n, margin } => {
                    json!({ "mode": "weighted_random", "top_n": top_n, "margin": f(margin) })
                }
            };
            out["curve_kinds"] = json!(UTILITY_CURVE_KINDS);
        }
        UtilityDoc::DetUtility(file) => {
            out["description"] = json!(file.name);
            out["inputs"] = json!(file.inputs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>());
            out["curve_kinds"] = json!(DET_CURVE_KINDS);
        }
    }
    let typed = typed_preview_inputs(params, editor, doc)?;
    out["catalogue_live"] = catalogue_live_json(doc, &typed);
    out["piecewise_controls"] = piecewise_controls_json(doc);
    if let Some(values) = params.get("preview") {
        let values = values.as_object().ok_or_else(|| {
            refused(
                "bad_op",
                "`preview` must be an object of input name -> number",
                "pass preview: { \"need\": 0.5 }",
            )
        })?;
        let inputs: Vec<(String, f32)> = values
            .iter()
            .filter_map(|(k, v)| v.as_f64().map(|v| (k.clone(), v as f32)))
            .collect();
        out["preview"] = preview(doc, &inputs).map_or(Value::Null, |p| {
            json!({
                "winner": p.winner,
                "options": p.options.iter().map(|o| json!({
                    "name": o.name,
                    "score": f(o.score),
                    "eligible": o.eligible,
                    "considerations": o.considerations.iter().map(|(input, raw, out)| json!({
                        "input": input, "raw": f(*raw), "output": f(*out),
                    })).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            })
        });
    }
    if params.get("ron").and_then(Value::as_bool).unwrap_or(false) {
        out["ron"] = doc.to_canonical().map_or(Value::Null, |t| json!(t));
    }
    Ok(out)
}

/// Preview numbers for `catalogue_live`: `params.preview` when the caller passed it, otherwise the
/// panel's stored inputs (missing names are 0).
fn typed_preview_inputs(
    params: &Value,
    editor: &UtilityEditor,
    doc: &UtilityDoc,
) -> Result<Vec<(String, f32)>, RpcError> {
    let names = preview_inputs(doc);
    let Some(values) = params.get("preview") else {
        return Ok(editor.ui.stored_inputs(&names));
    };
    let values = values.as_object().ok_or_else(|| {
        refused(
            "bad_op",
            "`preview` must be an object of input name -> number",
            "pass preview: { \"need\": 0.5 }",
        )
    })?;
    Ok(names
        .into_iter()
        .map(|name| {
            let value = values
                .get(&name)
                .and_then(Value::as_f64)
                .map(|v| v as f32)
                .unwrap_or(0.0);
            (name, value)
        })
        .collect())
}

/// `UtilityCatalogue::explain` rows for a `.detutility.ron`. `null` for a `.utility.ron` (that live
/// view is [`live_json`]).
fn catalogue_live_json(doc: &UtilityDoc, inputs: &[(String, f32)]) -> Value {
    if doc.kind() != UtilityKind::DetUtility {
        return Value::Null;
    }
    preview(doc, inputs).map_or(Value::Null, |decision| {
        json!({
            "winner": decision.winner,
            "options": decision.options.iter().map(|option| json!({
                "name": option.name,
                "score": f(option.score),
                "considerations": option.considerations.iter().map(|(input, raw, output)| json!({
                    "input": input,
                    "raw": f(*raw),
                    "output": f(*output),
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
        })
    })
}

/// Piecewise curves the panel draws point controls for.
fn piecewise_controls_json(doc: &UtilityDoc) -> Value {
    let UtilityDoc::Utility(def) = doc else {
        return json!([]);
    };
    let rows: Vec<Value> = def
        .actions
        .iter()
        .enumerate()
        .flat_map(|(option, action)| {
            action
                .considerations
                .iter()
                .enumerate()
                .filter(|(_, row)| row.curve.kind == regia_ai::CurveKind::Piecewise)
                .map(move |(consideration, row)| {
                    json!({
                        "option": option,
                        "consideration": consideration,
                        "points": row
                            .curve
                            .points
                            .iter()
                            .map(|point| json!([f(point.x), f(point.y)]))
                            .collect::<Vec<_>>(),
                    })
                })
        })
        .collect();
    json!(rows)
}

fn utility_edit_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let mut ops = Vec::new();
    if let Some(list) = params.get("ops") {
        let list = list.as_array().ok_or_else(|| {
            refused(
                "bad_op",
                "`ops` must be an array",
                "see book/agents/utility-editor.md",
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
            ops.push(serde_json::from_value::<UtilityOp>(op.clone()).map_err(|e| {
                refused(
                    "bad_op",
                    format!("op {i}: {e}"),
                    "see book/agents/utility-editor.md",
                )
            })?);
        }
    }
    let select = params.get("select").and_then(Value::as_i64);
    if ops.is_empty() && select.is_none() {
        return Err(refused(
            "missing_param",
            "pass `ops` or `select`",
            "see book/agents/utility-editor.md",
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
    let mut editor = world.resource_mut::<UtilityEditor>();
    if let Some(s) = select {
        let count = editor.doc.as_ref().map_or(0, UtilityDoc::option_count);
        editor.selected = match usize::try_from(s) {
            Ok(n) if n < count => Some(n),
            Ok(_) => {
                return Err(refused(
                    "bad_op",
                    format!("option {s} does not exist"),
                    "see editor.utility_state options",
                ));
            }
            Err(_) => None,
        };
    }
    let Some(doc) = editor.doc.as_ref() else {
        return Err(not_open());
    };
    let (valid, issue) = issue_json(doc);
    Ok(json!({
        "revision": editor.revision,
        "valid": valid,
        "issue": issue,
        "selected": editor.selected,
    }))
}

fn utility_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .map(|p| request_path(world, p))
        .transpose()?;
    let flag = |name: &str| params.get(name).and_then(Value::as_bool).unwrap_or(false);
    let options = SaveOptions {
        overwrite: flag("overwrite"),
        drop_unknown_fields: flag("drop_unknown_fields"),
    };
    let saved = save_document(world, path.as_deref(), options).map_err(|(reason, message)| match reason {
        "invalid_asset" => {
            let code = message.split(':').next().unwrap_or("").to_string();
            refused_with_code(
                "invalid_asset",
                &code,
                message,
                "fix the issue editor.utility_state reports, then save",
            )
        }
        "not_open" => not_open(),
        "disk_changed" => refused(
            "disk_changed",
            message,
            "nothing was written: editor.utility_open { path } reloads it (dropping your edits), \
                 overwrite: true keeps yours, or pass another path to save as",
        ),
        "unknown_field" => refused(
            "unknown_field",
            message,
            "nothing was written: fix the field in the file and reopen it, or pass drop_unknown_fields: true",
        ),
        _ => refused(
            "save_failed",
            message,
            "pass a writable path with the document's suffix",
        ),
    })?;
    let editor = world.resource::<UtilityEditor>();
    let kind = editor.doc.as_ref().map(|d| d.kind().name());
    Ok(json!({ "path": saved.path.display().to_string(), "kind": kind, "wrote": saved.wrote }))
}
