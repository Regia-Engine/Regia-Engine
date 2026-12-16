// SPDX-License-Identifier: MPL-2.0
//! The DSP graph editor's agent methods (`book/agents/dsp-graph.md`, spec 130 § 8, ADR-10788):
//! `editor.dsp_open`, `editor.dsp_new`, `editor.dsp_get`, `editor.dsp_edit`,
//! `editor.dsp_compile` and `editor.dsp_save`. The panel and these methods edit the same
//! document through the same functions in [`super::doc`].

use regia_agent::protocol::{self, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_audio::dsp_graph::{
    BusMeterDef, ConstantDef, DspGraphIssue, DspGraphView, DspTarget, GameParamDef, LayoutPos, LfoDef,
    LfoShape, MeterFigure, ModulationDef, ModulatorDef, ModulatorSource, PatchParamSourceDef, RandomDef,
    codes,
};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::canvas::{mixer_graph, place_patch_layers};
use super::doc::{
    DspGraphPanel, DspOp, SaveError, compile_graph, current_def, edit_graph, editor_codes, err, new_graph,
    open_graph, recompile, save_graph, target_kind,
};
use crate::audio_mixer_panel::{AudioMixerPanel, project_layout};
use crate::audio_patch_panel::AudioPatchPanel;
use crate::command::UndoStack;
use crate::data_panels::PanelError;
use crate::viewport_agent::Handler;

const HINT: &str = "see book/agents/dsp-graph.md";

/// Most ops one `editor.dsp_edit` call takes.
pub const MAX_OPS: usize = 512;

fn rpc(e: &PanelError) -> RpcError {
    e.rpc(HINT)
}

fn bad_op(message: impl Into<String>) -> PanelError {
    err(editor_codes::BAD_OP, message)
}

fn issue_json(i: &DspGraphIssue) -> Value {
    json!({ "code": i.code, "message": i.message, "modulator": i.modulator, "target": i.target })
}

/// An LFO shape's protocol name.
#[must_use]
pub fn shape_name(shape: LfoShape) -> &'static str {
    match shape {
        LfoShape::Sine => "sine",
        LfoShape::Triangle => "triangle",
        LfoShape::Saw => "saw",
        LfoShape::Square => "square",
    }
}

/// A meter figure's protocol name.
#[must_use]
pub fn figure_name(figure: MeterFigure) -> &'static str {
    match figure {
        MeterFigure::PeakDb => "peak_db",
        MeterFigure::RmsDb => "rms_db",
    }
}

fn shape_of(text: &str) -> Result<LfoShape, PanelError> {
    Ok(match text.to_ascii_lowercase().as_str() {
        "sine" => LfoShape::Sine,
        "triangle" => LfoShape::Triangle,
        "saw" => LfoShape::Saw,
        "square" => LfoShape::Square,
        _ => {
            return Err(err(
                codes::BAD_VALUE,
                format!("lfo shape must be sine, triangle, saw or square, got {text:?}"),
            ));
        }
    })
}

fn figure_of(text: &str) -> Result<MeterFigure, PanelError> {
    Ok(match text.to_ascii_lowercase().as_str() {
        "peak_db" | "peakdb" => MeterFigure::PeakDb,
        "rms_db" | "rmsdb" => MeterFigure::RmsDb,
        _ => {
            return Err(err(
                codes::BAD_VALUE,
                format!("bus_meter figure must be peak_db or rms_db, got {text:?}"),
            ));
        }
    })
}

fn obj<'a>(v: &'a Value, what: &str) -> Result<&'a serde_json::Map<String, Value>, PanelError> {
    v.as_object()
        .ok_or_else(|| bad_op(format!("`{what}` must be an object")))
}

fn str_field<'a>(m: &'a serde_json::Map<String, Value>, key: &str, at: &str) -> Result<&'a str, PanelError> {
    m.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| bad_op(format!("{at}: `{key}` (a string) is required")))
}

fn num_field(m: &serde_json::Map<String, Value>, key: &str, at: &str) -> Result<Option<f32>, PanelError> {
    match m.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_f64()
                .ok_or_else(|| err(codes::BAD_VALUE, format!("{at}: `{key}` must be a number")))?;
            let f = n as f32;
            if f.is_finite() {
                Ok(Some(f))
            } else {
                Err(err(
                    codes::BAD_VALUE,
                    format!("{at}: `{key}` must be a finite number"),
                ))
            }
        }
    }
}

fn need_num(m: &serde_json::Map<String, Value>, key: &str, at: &str) -> Result<f32, PanelError> {
    num_field(m, key, at)?.ok_or_else(|| bad_op(format!("{at}: `{key}` (a number) is required")))
}

fn refuse_unknown(m: &serde_json::Map<String, Value>, allowed: &[&str], at: &str) -> Result<(), PanelError> {
    match m.keys().find(|k| !allowed.contains(&k.as_str())) {
        Some(k) => Err(bad_op(format!(
            "{at}: unknown field `{k}` (allowed: {})",
            allowed.join(", ")
        ))),
        None => Ok(()),
    }
}

/// A modulator source from `kind` and its `fields` object (spec 130 § 2.3 field names).
///
/// # Errors
///
/// `dsp_bad_op` for an unknown kind, field or a missing required field; `dsp_bad_value` for a
/// number that is not finite or an unknown shape or figure.
pub fn source_of(kind: &str, fields: &Value) -> Result<ModulatorSource, PanelError> {
    let empty = serde_json::Map::new();
    let f = if fields.is_null() {
        &empty
    } else {
        obj(fields, "fields")?
    };
    let at = kind;
    Ok(match kind {
        "constant" => {
            refuse_unknown(f, &["value"], at)?;
            ModulatorSource::Constant(ConstantDef {
                value: num_field(f, "value", at)?.unwrap_or(0.0),
            })
        }
        "lfo" => {
            refuse_unknown(f, &["shape", "rate_hz", "phase"], at)?;
            let shape = match f.get("shape").and_then(Value::as_str) {
                Some(s) => shape_of(s)?,
                None => LfoShape::Sine,
            };
            ModulatorSource::Lfo(LfoDef {
                shape,
                rate_hz: need_num(f, "rate_hz", at)?,
                phase: num_field(f, "phase", at)?.unwrap_or(0.0),
            })
        }
        "random" => {
            refuse_unknown(f, &["rate_hz", "seed"], at)?;
            ModulatorSource::Random(RandomDef {
                rate_hz: need_num(f, "rate_hz", at)?,
                seed: match f.get("seed") {
                    None => 0,
                    Some(seed) => seed
                        .as_u64()
                        .ok_or_else(|| err(codes::BAD_VALUE, "random: `seed` must be a u64"))?,
                },
            })
        }
        "bus_meter" => {
            refuse_unknown(f, &["bus", "figure", "attack_secs", "release_secs"], at)?;
            ModulatorSource::BusMeter(BusMeterDef {
                bus: str_field(f, "bus", at)?.to_owned(),
                figure: match f.get("figure").and_then(Value::as_str) {
                    Some(s) => figure_of(s)?,
                    None => MeterFigure::PeakDb,
                },
                attack_secs: num_field(f, "attack_secs", at)?
                    .unwrap_or(regia_audio::dsp_graph::DEFAULT_ATTACK_SECS),
                release_secs: num_field(f, "release_secs", at)?
                    .unwrap_or(regia_audio::dsp_graph::DEFAULT_RELEASE_SECS),
            })
        }
        "patch_param" => {
            refuse_unknown(f, &["patch", "parameter"], at)?;
            ModulatorSource::PatchParam(PatchParamSourceDef {
                patch: str_field(f, "patch", at)?.to_owned(),
                parameter: str_field(f, "parameter", at)?.to_owned(),
            })
        }
        "game_param" => {
            refuse_unknown(f, &["name"], at)?;
            ModulatorSource::GameParam(GameParamDef {
                name: str_field(f, "name", at)?.to_owned(),
            })
        }
        other => {
            return Err(bad_op(format!(
                "modulator kind must be constant, lfo, random, bus_meter, patch_param or game_param, \
                 got {other:?}"
            )));
        }
    })
}

/// A modulator's kind-specific fields as `editor.dsp_get` reports them.
#[must_use]
pub fn fields_json(m: &ModulatorDef) -> (&'static str, Value) {
    match m.source() {
        Some(ModulatorSource::Constant(c)) => ("constant", json!({ "value": c.value })),
        Some(ModulatorSource::Lfo(l)) => (
            "lfo",
            json!({ "shape": shape_name(l.shape), "rate_hz": l.rate_hz, "phase": l.phase }),
        ),
        Some(ModulatorSource::Random(r)) => ("random", json!({ "rate_hz": r.rate_hz, "seed": r.seed })),
        Some(ModulatorSource::BusMeter(b)) => (
            "bus_meter",
            json!({ "bus": b.bus, "figure": figure_name(b.figure), "attack_secs": b.attack_secs,
                    "release_secs": b.release_secs }),
        ),
        Some(ModulatorSource::PatchParam(p)) => (
            "patch_param",
            json!({ "patch": p.patch, "parameter": p.parameter }),
        ),
        Some(ModulatorSource::GameParam(g)) => ("game_param", json!({ "name": g.name })),
        None => ("invalid", Value::Null),
    }
}

/// A modulation target from its object: `{ kind: bus_volume | bus_filter_cutoff, bus }`,
/// `{ kind: send_level, bus, send }` or `{ kind: patch_parameter, patch, parameter }`.
///
/// # Errors
///
/// `dsp_unknown_target` when it is missing or malformed; `dsp_param_not_live` for a kind that
/// is not one of the four live targets.
pub fn target_of(v: &Value) -> Result<DspTarget, PanelError> {
    let m = v.as_object().ok_or_else(|| {
        err(
            editor_codes::UNKNOWN_TARGET,
            "`target` must be an object { kind, bus?, send?, patch?, parameter? }",
        )
    })?;
    let at = "target";
    let s = |key: &str| {
        m.get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| err(editor_codes::UNKNOWN_TARGET, format!("{at}: `{key}` is required")))
    };
    let kind = s("kind")?;
    let target = match kind.as_str() {
        "bus_volume" => DspTarget::BusVolume { bus: s("bus")? },
        "bus_filter_cutoff" => DspTarget::BusFilterCutoff { bus: s("bus")? },
        "send_level" => DspTarget::SendLevel {
            bus: s("bus")?,
            send: s("send")?,
        },
        "patch_parameter" => DspTarget::PatchParameter {
            patch: s("patch")?,
            parameter: s("parameter")?,
        },
        other => {
            return Err(err(
                codes::PARAM_NOT_LIVE,
                format!(
                    "target kind {other:?} has no live handle; the live targets are bus_volume, \
                     bus_filter_cutoff, send_level and patch_parameter"
                ),
            ));
        }
    };
    Ok(target)
}

fn target_json(t: &DspTarget) -> Value {
    match t {
        DspTarget::BusVolume { bus } | DspTarget::BusFilterCutoff { bus } => {
            json!({ "kind": target_kind(t), "bus": bus })
        }
        DspTarget::SendLevel { bus, send } => json!({ "kind": target_kind(t), "bus": bus, "send": send }),
        DspTarget::PatchParameter { patch, parameter } => {
            json!({ "kind": target_kind(t), "patch": patch, "parameter": parameter })
        }
    }
}

fn pos_of(v: Option<&Value>, at: &str) -> Result<LayoutPos, PanelError> {
    let v = v.ok_or_else(|| bad_op(format!("{at}: `at` ({{ x, y }} or [x, y]) is required")))?;
    let (x, y) = match v {
        Value::Array(a) if a.len() == 2 => (a[0].as_f64(), a[1].as_f64()),
        Value::Object(m) => (
            m.get("x").and_then(Value::as_f64),
            m.get("y").and_then(Value::as_f64),
        ),
        _ => (None, None),
    };
    match (x, y) {
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Ok(LayoutPos {
            x: x as f32,
            y: y as f32,
        }),
        _ => Err(err(
            codes::BAD_VALUE,
            format!("{at}: `at` must be {{ x, y }} or [x, y] with finite numbers"),
        )),
    }
}

fn index_of(m: &serde_json::Map<String, Value>, at: &str) -> Result<usize, PanelError> {
    m.get("index")
        .and_then(Value::as_u64)
        .and_then(|i| usize::try_from(i).ok())
        .ok_or_else(|| bad_op(format!("{at}: `index` (a modulation index) is required")))
}

fn curve_of(v: Option<&Value>, at: &str) -> Result<Option<Vec<(f32, f32)>>, PanelError> {
    let Some(v) = v else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    let points = v
        .as_array()
        .ok_or_else(|| bad_op(format!("{at}: `points` must be an array of [x, y]")))?;
    let mut out = Vec::with_capacity(points.len());
    for p in points {
        let pos = pos_of(Some(p), at)?;
        out.push((pos.x, pos.y));
    }
    Ok(Some(out))
}

/// Parses one `editor.dsp_edit` op.
///
/// # Errors
///
/// `dsp_bad_op`, `dsp_bad_value`, `dsp_unknown_target` or `dsp_param_not_live`.
pub fn op_of(v: &Value) -> Result<DspOp, PanelError> {
    let m = obj(v, "op")?;
    let op = str_field(m, "op", "op")?;
    let at = op;
    Ok(match op {
        "add_modulator" => {
            let name = str_field(m, "name", at)?;
            let kind = str_field(m, "kind", at)?;
            let source = source_of(kind, m.get("fields").unwrap_or(&Value::Null))?;
            DspOp::AddModulator(ModulatorDef::new(name, source))
        }
        "remove_modulator" => DspOp::RemoveModulator(str_field(m, "name", at)?.to_owned()),
        "set_modulator" => {
            let name = str_field(m, "name", at)?;
            let kind = str_field(m, "kind", at)?;
            let source = source_of(kind, m.get("fields").unwrap_or(&Value::Null))?;
            DspOp::SetModulator(name.to_owned(), source)
        }
        "add_modulation" => {
            let target = target_of(m.get("target").unwrap_or(&Value::Null))?;
            let mut def = ModulationDef::new(target, str_field(m, "from", at)?, need_num(m, "amount", at)?);
            def.curve = curve_of(m.get("curve"), at)?;
            if let Some(on) = m.get("enabled").and_then(Value::as_bool) {
                def.enabled = on;
            }
            DspOp::AddModulation(def)
        }
        "remove_modulation" => DspOp::RemoveModulation(index_of(m, at)?),
        "set_amount" => DspOp::SetAmount(index_of(m, at)?, need_num(m, "amount", at)?),
        "set_curve" => DspOp::SetCurve(index_of(m, at)?, curve_of(m.get("points"), at)?),
        "set_enabled" => DspOp::SetEnabled(
            index_of(m, at)?,
            m.get("enabled")
                .and_then(Value::as_bool)
                .ok_or_else(|| bad_op(format!("{at}: `enabled` (a boolean) is required")))?,
        ),
        "add_note" => DspOp::AddNote(str_field(m, "text", at)?.to_owned(), pos_of(m.get("at"), at)?),
        "move_node" => DspOp::MoveNode(str_field(m, "key", at)?.to_owned(), pos_of(m.get("at"), at)?),
        "set_view" => {
            let name = str_field(m, "view", at)?;
            DspOp::SetView(DspGraphView::parse(name).ok_or_else(|| {
                err(
                    codes::BAD_VALUE,
                    format!("set_view: `view` must be chain or free, got {name:?}"),
                )
            })?)
        }
        "set_tick_hz" => DspOp::SetTickHz(
            m.get("tick_hz")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| bad_op("set_tick_hz: `tick_hz` (a whole number) is required"))?,
        ),
        other => {
            return Err(bad_op(format!(
                "unknown op {other:?}: add_modulator, remove_modulator, set_modulator, add_modulation, \
                 remove_modulation, set_amount, set_curve, set_enabled, add_note, move_node, set_view or \
                 set_tick_hz (the mixer and patch ops are not in this version, see the page)"
            )));
        }
    })
}

fn issues_of(world: &World) -> (Value, Value) {
    match world
        .get_resource::<DspGraphPanel>()
        .and_then(DspGraphPanel::last_compile)
    {
        Some(view) => (
            json!(view.report.graph_hash),
            Value::Array(view.report.issues.iter().map(issue_json).collect()),
        ),
        None => (Value::Null, json!([])),
    }
}

/// The open document as `editor.dsp_get` returns it.
fn doc_json(world: &World) -> Value {
    let Some(panel) = world.get_resource::<DspGraphPanel>() else {
        return json!({ "open": false });
    };
    let Some(doc) = panel.doc() else {
        return json!({ "open": false });
    };
    let (graph_hash, errors) = issues_of(world);
    let modulators: Vec<Value> = doc
        .def
        .modulators
        .iter()
        .map(|m| {
            let (kind, fields) = fields_json(m);
            json!({ "name": m.name, "kind": kind, "fields": fields })
        })
        .collect();
    let modulations: Vec<Value> = doc
        .def
        .modulations
        .iter()
        .enumerate()
        .map(|(i, m)| {
            json!({ "index": i, "target": target_json(&m.target), "label": m.target.label(), "from": m.from,
                    "amount": m.amount, "curve": m.curve, "enabled": m.enabled })
        })
        .collect();
    let live = world
        .get_resource::<regia_audio::Audio>()
        .and_then(|a| serde_json::to_value(a.dsp_state()).ok())
        .unwrap_or(Value::Null);
    json!({
        "open": true,
        "path": doc.path,
        "dirty": doc.dirty(),
        "on_disk": doc.original.is_some(),
        "tick_hz": doc.def.tick_hz,
        "view": doc.def.layout.view.as_str(),
        "modulators": modulators,
        "modulations": modulations,
        "layout": {
            "nodes": doc.def.layout.nodes.keys().collect::<Vec<_>>(),
            "notes": doc.def.layout.notes.iter().map(|(_, t)| t).collect::<Vec<_>>(),
            "patches": doc.def.layout.patches.keys().collect::<Vec<_>>(),
        },
        "graph_hash": graph_hash,
        "errors": errors,
        "live": live,
        "undo_depth": world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth),
    })
}

fn path_param(params: &Value) -> Result<Option<&str>, RpcError> {
    match params.get("path") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(RpcError::invalid_params("`path` must be a string")),
    }
}

/// Compiles against current project names (so `graph_hash` and `errors` are fresh) and
/// returns `editor.dsp_get`'s document.
fn compiled_doc(world: &mut World) -> Result<Value, RpcError> {
    recompile(world).map_err(|e| rpc(&e))?;
    Ok(doc_json(world))
}

fn dsp_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    open_graph(world, path_param(params)?).map_err(|e| rpc(&e))?;
    compiled_doc(world)
}

fn dsp_new(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    new_graph(world, path_param(params)?).map_err(|e| rpc(&e))?;
    compiled_doc(world)
}

fn dsp_get(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    current_def(world).map_err(|e| rpc(&e))?;
    Ok(doc_json(world))
}

fn dsp_canvas(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!("editor.dsp_canvas").entered();
    let doc = world.get_resource::<DspGraphPanel>().and_then(DspGraphPanel::doc);
    let def = doc.map(|doc| &doc.def);
    match params.get("view") {
        Some(Value::String(view)) if view == "patch" => {
            let Some(panel) = world.get_resource::<AudioPatchPanel>() else {
                return Ok(json!({ "view": "patch", "open": false }));
            };
            let Some(view) = panel.view() else {
                return Ok(json!({ "view": "patch", "open": false }));
            };
            let graph = panel.canvas().cloned().map(|mut graph| {
                if let Some(def) = def {
                    place_patch_layers(&mut graph, &def.layout, &view.path);
                }
                graph
            });
            let available = graph.is_some();
            let graph = graph.unwrap_or_default();
            Ok(json!({
                "view": "patch",
                "open": true,
                "available": available,
                "path": view.path,
                "name": view.name,
                "version": view.version,
                "engine_version": view.engine_version,
                "body_error": view.body_error,
                "nodes": graph.nodes,
                "wires": graph.wires,
            }))
        }
        view if view.is_none() || view.and_then(Value::as_str) == Some("mixer") => {
            let panel = world
                .get_resource::<AudioMixerPanel>()
                .filter(|panel| !panel.buses().is_empty());
            let (layout, error) =
                panel.map_or_else(|| project_layout(world), |panel| (panel.layout_now(), None));
            let graph = mixer_graph(&layout, def, |name| {
                panel.map_or(regia_audio::bus_meter::BusMeterReading::SILENT, |panel| {
                    panel.meter(name)
                })
            });
            let view = def.map_or(DspGraphView::Chain, |def| def.layout.view);
            Ok(json!({
                "view": view.as_str(),
                "graph_path": doc.map(|doc| &doc.path),
                "nodes": graph.nodes,
                "wires": graph.wires,
                "notes": def.map(|def| def.layout.notes.as_slice()).unwrap_or_default(),
                "snapshots": layout.snapshots.iter().map(|snapshot| &snapshot.name).collect::<Vec<_>>(),
                "layout_error": error,
            }))
        }
        _ => Err(RpcError::invalid_params("view must be mixer or patch")),
    }
}

fn dsp_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let ops = params
        .get("ops")
        .and_then(Value::as_array)
        .ok_or_else(|| rpc(&bad_op("`ops` (an array of op objects) is required")))?;
    if ops.is_empty() || ops.len() > MAX_OPS {
        return Err(rpc(&bad_op(format!(
            "`ops` must hold 1..={MAX_OPS} ops, got {}",
            ops.len()
        ))));
    }
    let ops = ops
        .iter()
        .enumerate()
        .map(|(i, v)| {
            op_of(v).map_err(|e| PanelError {
                message: format!("ops[{i}]: {}", e.message),
                ..e
            })
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| rpc(&e))?;
    let changed = edit_graph(world, &ops).map_err(|e| rpc(&e))?;
    let mut out = doc_json(world);
    out["changed"] = json!(changed);
    Ok(out)
}

fn dsp_compile(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let view = compile_graph(world).map_err(|e| rpc(&e))?;
    let path = world
        .get_resource::<DspGraphPanel>()
        .and_then(DspGraphPanel::doc)
        .map(|d| d.path.clone())
        .unwrap_or_default();
    Ok(json!({
        "ok": view.report.ok(),
        "graph_hash": view.report.graph_hash,
        "modulators": view.report.modulators,
        "targets": view.report.targets,
        "errors": view.report.issues.iter().map(issue_json).collect::<Vec<_>>(),
        "diff": [{ "file": path, "bytes_written": view.bytes_to_write }],
    }))
}

fn dsp_save(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    match save_graph(world) {
        Ok(out) => {
            let (written, untouched) = match out.written {
                Some(bytes) => (vec![json!({ "path": out.path, "bytes": bytes })], vec![]),
                None => (vec![], vec![json!(out.path)]),
            };
            Ok(json!({ "written": written, "untouched": untouched, "graph_hash": out.graph_hash }))
        }
        Err(SaveError::Panel(e)) => Err(rpc(&e)),
        Err(SaveError::Invalid(issues)) => {
            let first = issues.first().map_or(codes::BAD_VALUE, |i| i.code);
            Err(RpcError {
                code: protocol::INVALID_PARAMS,
                message: format!(
                    "the graph has {} issue(s); nothing was written: {}",
                    issues.len(),
                    issues
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
                data: Some(json!({
                    "code": "F0002",
                    "reason": first,
                    "hint": HINT,
                    "issues": issues.iter().map(issue_json).collect::<Vec<_>>(),
                })),
            })
        }
    }
}

const PATH_PARAMS: &[ParamSchema] = &[ParamSchema {
    name: "path",
    kind: "string",
    required: false,
    description: "Project-relative .ron path of the graph (default config/audio_graph.ron).",
}];

const EDIT_PARAMS: &[ParamSchema] = &[ParamSchema {
    name: "ops",
    kind: "array",
    required: true,
    description: "1..=512 ops, applied all or nothing as one undo entry: add_modulator { name, kind, fields }, \
        remove_modulator { name }, set_modulator { name, kind, fields }, add_modulation { target: { kind, bus?, \
        send?, patch?, parameter? }, from, amount, curve?, enabled? }, remove_modulation { index }, set_amount \
        { index, amount }, set_curve { index, points }, set_enabled { index, enabled }, add_note { text, at }, \
        move_node { key, at }, set_view { view: chain | free }, set_tick_hz { tick_hz }.",
}];

const DOC_RESULT: &str = "{ open, path, dirty, on_disk, tick_hz, view, modulators: [{ name, kind, fields }], \
    modulations: [{ index, target, label, from, amount, curve, enabled }], layout: { nodes, notes, patches }, \
    graph_hash, errors: [{ code, message, modulator, target }], live, undo_depth }";

/// The DSP graph editor's agent methods.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.dsp_open",
                tool: "dsp_open",
                description: "Open a DSP graph file (spec 130; default config/audio_graph.ron) in the DSP Graph \
                    panel. A file that breaks a validation rule still opens; its issues are in errors. Returns the \
                    document with its runtime graph_hash.",
                params: PATH_PARAMS,
                result: DOC_RESULT,
                mutating: false,
                permission: Permission::Read,
            },
            dsp_open as Handler,
        ),
        (
            MethodSchema {
                name: "editor.dsp_new",
                tool: "dsp_new",
                description: "Start a new, empty DSP graph for a path (default config/audio_graph.ron) in the DSP \
                    Graph panel; fails with dsp_file_exists when the file is there. Nothing is written until \
                    editor.dsp_save.",
                params: PATH_PARAMS,
                result: DOC_RESULT,
                mutating: true,
                permission: Permission::Assets,
            },
            dsp_new as Handler,
        ),
        (
            MethodSchema {
                name: "editor.dsp_get",
                tool: "dsp_get",
                description: "The open DSP graph: modulators with their fields, modulations, layout keys, dirty \
                    flag, the last compile's graph_hash and errors, and the runtime's live state (audio.dsp_state) \
                    when the world has a mixer.",
                params: &[],
                result: DOC_RESULT,
                mutating: false,
                permission: Permission::Read,
            },
            dsp_get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.dsp_edit",
                tool: "dsp_edit",
                description: "Edit the open DSP graph with a list of ops, all or nothing, as one undo entry. Names \
                    that do not resolve in the project are not refused here; they are in the returned errors (the \
                    compile runs after the edit).",
                params: EDIT_PARAMS,
                result: "the editor.dsp_get document plus { changed }",
                mutating: true,
                permission: Permission::EditScene,
            },
            dsp_edit as Handler,
        ),
        (
            MethodSchema {
                name: "editor.dsp_compile",
                tool: "dsp_compile",
                description: "Validate the open DSP graph with the runtime's compile: every issue at once (names \
                    against config/audio.ron and the project's patches, caps, numbers, curves, and dsp_graph_cycle \
                    for a modulation loop through patch parameters), the runtime graph_hash, and what Write \
                    targets would write. Writes nothing.",
                params: &[],
                result: "{ ok, graph_hash, modulators, targets, errors: [{ code, message, modulator, target }], \
                    diff: [{ file, bytes_written }] }",
                mutating: false,
                permission: Permission::Read,
            },
            dsp_compile as Handler,
        ),
        (
            MethodSchema {
                name: "editor.dsp_save",
                tool: "dsp_save",
                description: "Write targets: compile, and when the graph has no issue write its file atomically \
                    with the format's serializer (an unchanged file keeps its bytes). With any issue nothing is \
                    written and the error's reason is the first issue's code (data.issues lists them all).",
                params: &[],
                result: "{ written: [{ path, bytes }], untouched: [path], graph_hash }",
                mutating: true,
                permission: Permission::Assets,
            },
            dsp_save as Handler,
        ),
        (
            MethodSchema {
                name: "editor.dsp_canvas",
                tool: "dsp_canvas",
                description: "Read nodes and wires for the DSP mixer canvas or the opened audio patch. Mixer follows \
                    the current chain/free mode and Audio Mixer state. Patch follows editor.audio_patch_open. \
                    The method leaves document and view state unchanged.",
                params: &[ParamSchema {
                    name: "view",
                    kind: "string",
                    required: false,
                    description: "mixer (default) or patch.",
                }],
                result: "{ view, nodes, wires, ... } or { view: patch, open: false }",
                mutating: false,
                permission: Permission::Read,
            },
            dsp_canvas as Handler,
        ),
    ]
}
