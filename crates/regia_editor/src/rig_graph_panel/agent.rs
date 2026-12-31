// SPDX-License-Identifier: MPL-2.0
//! The Rig Graph's agent-protocol surface (spec 104 § 9, ADR-10790): `riggraph.*` methods that
//! open, read, edit, pose and save the document the Rig Graph panel shows
//! (`book/agents/rig-graph.md`).
//!
//! The methods drive the panel's own state ([`super::RigGraphEditor`]) through the panel's own
//! operations, so an agent edit and a panel edit are the same edit: one entry on the shared undo
//! stack each (`editor.undo` reverts it), the same loader (`RigGraphDocument::from_ron_str`), the
//! same canonical writer and the same solve pass. Errors are `F0002` with `data.reason` set to a
//! lowercase code of spec 104 § 9 (`rig_not_open`, `invalid_document`, `unknown_control`,
//! `solve_diverged`, …); the book page lists every one.
//!
//! The prefix is `riggraph` (ADR-10625). There is no `editor.rig_*` method.

use std::sync::Arc;

use serde_json::{Map, Value, json};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_animation::rig_graph::{
    ChainLimits, CompiledBinding, ConstraintKind, ControlInput, ControlMode, MirrorAxis, MirrorSetup,
    RigChain, RigConstraint, RigControl, RigGraphDocument, RigInputs, RigSolverKind, solve_into,
};
use regia_animation::skeleton::Skeleton;
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;

use super::{
    RigGraphEditor, RigPanelError, commit, editor_mut, is_riggraph_path, preview_clips, preview_skeleton,
};

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// The most sub-steps one `riggraph.solve` runs (spec 104 § 9).
pub const MAX_SOLVE_STEPS: u64 = 64;

/// A `riggraph.solve` step that moves any joint farther than this, meters, is refused as
/// `solve_diverged` and the pose is left as it was (spec 104 § 9: the numeric blow-up guard).
pub const DIVERGED_STEP_M: f32 = 1.0;

/// Every error code a `riggraph.*` method answers in `data.reason`, in the book page's order.
pub const RIGGRAPH_ERROR_CODES: [&str; 26] = [
    "rig_not_open",
    "invalid_document",
    "duplicate_control",
    "duplicate_chain",
    "duplicate_chain_span",
    "duplicate_binding",
    "duplicate_constraint",
    "duplicate_pose",
    "unknown_control",
    "unknown_chain",
    "unknown_constraint",
    "unknown_joint",
    "unknown_preset",
    "chain_not_a_chain",
    "chain_not_two_bone",
    "cyclic_constraint",
    "bad_setting",
    "bad_mirror",
    "solve_diverged",
    "bad_path",
    "open_failed",
    "save_failed",
    "unknown_clip",
    "path_outside_project",
    "no_rig",
    "rig_mismatch",
];

const PAGE: &str = "see book/agents/rig-graph.md";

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

/// Every `riggraph.*` method with its handler.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "riggraph.open",
                "riggraph_open",
                "Open a .riggraph.ron in the Rig Graph panel (through the format's loader) or start a new \
                 document (create: true), compiled against a preview rig. The working pose starts at the \
                 bind pose.",
                &const {
                    [
                        p(
                            "path",
                            "string",
                            false,
                            "Project-relative or absolute .riggraph.ron path (required unless create).",
                        ),
                        p(
                            "create",
                            "boolean",
                            false,
                            "Start a new document (the panel's New), saved to `path` later.",
                        ),
                        p(
                            "rig",
                            "string",
                            false,
                            "\"selected\" (default: the Animation editor's rig, else the demo biped) or \"demo\".",
                        ),
                    ]
                },
                "{ path, skeleton, joints, valid, error, counts: { controls, chains, constraints, presets }, \
                 pose_hash, dirty }",
                true,
            ),
            riggraph_open as Handler,
        ),
        (
            m(
                "riggraph.state",
                "riggraph_state",
                "The open document: controls (binding, space, shape, mode, target, position), chains, \
                 constraints, presets, mirror setup, compile validity, the working pose's source and its \
                 64-bit pose hash. `joints: true` adds the preview rig's joint names and parents.",
                &const {
                    [p(
                        "joints",
                        "boolean",
                        false,
                        "Include the skeleton's joints (name, parent).",
                    )]
                },
                "{ path, dirty, revision, skeleton, valid, error, mirror, mirror_follow, controls, chains, \
                 constraints, presets, source, pose_hash, selected, joints? }",
                false,
            ),
            riggraph_state as Handler,
        ),
        (
            m(
                "riggraph.control",
                "riggraph_control",
                "Author controls, one undo entry per call: op add { name, control }, remove { name }, rename \
                 { name, to } (constraints follow), set { name, fields } (a shallow merge over the control's \
                 fields), mode { controls | name, mode } (FK/IK without moving the pose; one entry for the \
                 whole list).",
                &const {
                    [
                        p(
                            "op",
                            "string",
                            true,
                            "\"add\", \"remove\", \"rename\", \"set\" or \"mode\".",
                        ),
                        p("name", "string", false, "The control."),
                        p(
                            "control",
                            "object",
                            false,
                            "add: the control's fields (binding and space required; shape Box, size 0.05 \
                             and the binding's mode by default).",
                        ),
                        p(
                            "fields",
                            "object",
                            false,
                            "set: fields to replace (shape, size, color, space, binding, mode).",
                        ),
                        p("to", "string", false, "rename: the new name."),
                        p("mode", "string", false, "mode: \"fk\" or \"ik\"."),
                        p(
                            "controls",
                            "array",
                            false,
                            "mode: the control names switched together.",
                        ),
                    ]
                },
                "{ revision, controls, valid, pose_hash }",
                true,
            ),
            riggraph_control as Handler,
        ),
        (
            m(
                "riggraph.chain",
                "riggraph_chain",
                "Author chains, one undo entry per call: op add { name, root, tip, solver, iterations?, \
                 tolerance?, limits? }, remove { name }, set { name, ...fields } (null clears an optional \
                 field).",
                &const {
                    [
                        p("op", "string", true, "\"add\", \"remove\" or \"set\"."),
                        p("name", "string", true, "The chain."),
                        p("root", "string", false, "First joint."),
                        p("tip", "string", false, "Last joint (a descendant of root)."),
                        p("solver", "string", false, "\"two_bone\", \"fabrik\" or \"ccd\"."),
                        p("iterations", "integer", false, "Iteration cap, 1..=256."),
                        p("tolerance", "number", false, "Tolerance, meters (> 0)."),
                        p(
                            "limits",
                            "object",
                            false,
                            "Joint limits (the Anim Graph ChainIK node's shape).",
                        ),
                    ]
                },
                "{ revision, chains, valid }",
                true,
            ),
            riggraph_chain as Handler,
        ),
        (
            m(
                "riggraph.constraint",
                "riggraph_constraint",
                "Author constraints, one undo entry per call: op add { name, on, kind, target, axis?, up?, \
                 weight?, enabled?, maintain_offset? }, remove { name }, set { name, ...fields }.",
                &const {
                    [
                        p("op", "string", true, "\"add\", \"remove\" or \"set\"."),
                        p("name", "string", true, "The constraint."),
                        p("on", "string", false, "The constrained control."),
                        p(
                            "kind",
                            "string",
                            false,
                            "\"point\", \"orient\", \"parent\" or \"aim\".",
                        ),
                        p("target", "string", false, "The target control."),
                        p(
                            "axis",
                            "array",
                            false,
                            "aim: the aiming axis [x, y, z] (default [0, 0, -1]).",
                        ),
                        p("up", "array", false, "aim: the axis kept toward rig +Y, or null."),
                        p("weight", "number", false, "Blend weight in [0, 1] (default 1)."),
                        p("enabled", "boolean", false, "Default true."),
                        p("maintain_offset", "boolean", false, "Default false."),
                    ]
                },
                "{ revision, constraints, valid }",
                true,
            ),
            riggraph_constraint as Handler,
        ),
        (
            m(
                "riggraph.mirror",
                "riggraph_mirror",
                "Set or clear the document's mirror setup, one undo entry: axis (\"x\", \"y\" or \"z\") and \
                 pairs (name-token pairs such as [[\"_l\", \"_r\"]]); `clear: true` removes it.",
                &const {
                    [
                        p(
                            "axis",
                            "string",
                            false,
                            "The mirror plane's normal: \"x\", \"y\" or \"z\".",
                        ),
                        p(
                            "pairs",
                            "array",
                            false,
                            "Token pairs [[left, right], ...], each matched as a delimited name segment.",
                        ),
                        p("clear", "boolean", false, "Remove the mirror setup."),
                    ]
                },
                "{ revision, mirror, valid, error }",
                true,
            ),
            riggraph_mirror as Handler,
        ),
        (
            m(
                "riggraph.pose",
                "riggraph_pose",
                "The working pose: op get { joints? } (local TRS, the editor.sample_into shape), set { joint, \
                 translation?, rotation?, scale? }, bind / reset (the bind pose), clip { clip, time } (seed \
                 from a preview-rig clip), graph { params?, advance? } (seed from the Anim Graph preview at \
                 speed 1.0), mirror (the whole pose through the mirror setup), preset { preset: apply | save | \
                 rename | delete, name, to? }. Each change is one undo entry.",
                &const {
                    [
                        p(
                            "op",
                            "string",
                            true,
                            "\"get\", \"set\", \"bind\", \"reset\", \"clip\", \"graph\", \"mirror\" or \"preset\".",
                        ),
                        p("joints", "array", false, "get: joint names (default all)."),
                        p("joint", "string", false, "set: the joint."),
                        p("translation", "array", false, "set: local translation [x, y, z]."),
                        p("rotation", "array", false, "set: local rotation [x, y, z, w]."),
                        p("scale", "array", false, "set: local scale [x, y, z]."),
                        p("clip", "string", false, "clip: the clip name."),
                        p("time", "number", false, "clip: seconds (>= 0)."),
                        p(
                            "preset",
                            "string",
                            false,
                            "preset: \"apply\", \"save\", \"rename\" or \"delete\".",
                        ),
                        p("name", "string", false, "preset: the preset name."),
                        p("to", "string", false, "preset rename: the new name."),
                        p(
                            "params",
                            "object",
                            false,
                            "graph: Anim Graph preview parameters {name: value}.",
                        ),
                        p(
                            "advance",
                            "number",
                            false,
                            "graph: seconds the preview advances (60 Hz steps, speed 1.0), 0..=60.",
                        ),
                    ]
                },
                "{ pose_hash, source, joints? }",
                true,
            ),
            riggraph_pose as Handler,
        ),
        (
            m(
                "riggraph.solve",
                "riggraph_solve",
                "The headless drag: move one control to translation (an IK effector or pole) or turn it to \
                 rotation (an FK control; rig space), in `steps` equal sub-steps (1..=64, default 1), one \
                 solve pass per step, one undo entry. A step that moves a joint more than 1 m is refused \
                 (solve_diverged) and the pose is left as it was.",
                &const {
                    [
                        p("control", "string", true, "The control."),
                        p(
                            "translation",
                            "array",
                            false,
                            "Target position [x, y, z], rig space.",
                        ),
                        p(
                            "rotation",
                            "array",
                            false,
                            "Target rotation [x, y, z, w], rig space.",
                        ),
                        p("steps", "integer", false, "Sub-steps, 1..=64 (default 1)."),
                        p(
                            "mirror_follow",
                            "boolean",
                            false,
                            "Set the panel's Mirror follow toggle first (the partner chain follows).",
                        ),
                    ]
                },
                "{ pose_hash, moved, residual_m, mirrored_chains, steps }",
                true,
            ),
            riggraph_solve as Handler,
        ),
        (
            m(
                "riggraph.save",
                "riggraph_save",
                "Save the open document as canonical .riggraph.ron (to `path`, or where it was opened), \
                 atomically; an unchanged document re-saves byte for byte.",
                &const { [p("path", "string", false, "Save as this path.")] },
                "{ path, bytes, dirty }",
                true,
            ),
            riggraph_save as Handler,
        ),
        (
            m(
                "riggraph.viewport",
                "riggraph_viewport",
                "The level-viewport posing tool (spec 104 § 7): optionally turn it on or off and place the \
                 rig in the level, then list the visible controls as gizmos at their level transforms \
                 (shape, pick half size, the handle a selected control shows, selection and mirror-partner \
                 tint). View state only: no undo entry.",
                &const {
                    [
                        p("active", "boolean", false, "Turn the posing tool on or off."),
                        p(
                            "rig_to_world",
                            "array",
                            false,
                            "Where the rig stands: a 4x4 matrix, 16 numbers, column-major.",
                        ),
                    ]
                },
                "{ active, rig_to_world, gizmos: [{ control, position, rotation, shape, half_size, handle, \
                 selected, partner }] }",
                true,
            ),
            riggraph_viewport as Handler,
        ),
        (
            m(
                "riggraph.pick",
                "riggraph_pick",
                "Pick controls with a level-space ray, as a viewport click does: ray against each visible \
                 control's shape bounds, nearest first. With select (default true) the nearest hit becomes \
                 the selection, or with through the hit behind the selected control (the Alt-click \
                 pick-through). Selection is view state: no undo entry.",
                &const {
                    [
                        p("origin", "array", true, "Ray origin [x, y, z], level space."),
                        p(
                            "direction",
                            "array",
                            true,
                            "Ray direction [x, y, z], level space (any length > 0).",
                        ),
                        p(
                            "through",
                            "boolean",
                            false,
                            "Pick through: select the hit behind the selected control.",
                        ),
                        p(
                            "select",
                            "boolean",
                            false,
                            "Select the picked control (default true).",
                        ),
                    ]
                },
                "{ hits: [{ control, distance }], picked, selected }",
                true,
            ),
            riggraph_pick as Handler,
        ),
        (
            m(
                "riggraph.key",
                "riggraph_key",
                "Key the working pose into a clip of the Animation editor's preview rig, one undo entry: at \
                 time (default the seeded clip time, else the Clip panel's playhead) on clip (default the \
                 clip the pose was seeded from, else the Clip panel's clip). By default every joint whose \
                 pose differs from the clip there is keyed; controls names the controls (or joints) to key; \
                 all keys every joint. Keys live in the editor session, as the tween's do.",
                &const {
                    [
                        p("clip", "string", false, "The clip keyed."),
                        p("time", "number", false, "Seconds, 0..=the clip's duration."),
                        p(
                            "controls",
                            "array",
                            false,
                            "Control or joint names: key the joints they drive.",
                        ),
                        p("all", "boolean", false, "Key every joint."),
                    ]
                },
                "{ clip, time, keys: [{ joint, translation, rotation, scale }], pushed }",
                true,
            ),
            riggraph_key as Handler,
        ),
        (
            m(
                "riggraph.gesture",
                "riggraph_gesture",
                "Drive the level-viewport posing gestures with level-space rays, as the pointer does \
                 (spec 104 § 7). press picks like riggraph.pick and starts a drag on the picked control: \
                 a translating control or a skeleton root moves on the plane through it facing view_normal, \
                 an FK control turns about view_normal (turn: a root turns instead); through picks behind \
                 the selection without a drag; double selects the effector of the IK chain whose bone the \
                 ray passes within bone_radius. move follows the ray with the drag. release ends it, one \
                 undo entry; cancel restores the pose and pushes nothing (Esc). toggle_mode switches the \
                 selected IK effector between FK and IK, one undo entry (Tab).",
                &const {
                    [
                        p(
                            "op",
                            "string",
                            true,
                            "press | move | release | cancel | toggle_mode.",
                        ),
                        p(
                            "origin",
                            "array",
                            false,
                            "Ray origin [x, y, z], level space (press, move).",
                        ),
                        p(
                            "direction",
                            "array",
                            false,
                            "Ray direction [x, y, z], level space, non-zero (press, move).",
                        ),
                        p(
                            "view_normal",
                            "array",
                            false,
                            "The camera's forward axis (press; default the ray direction).",
                        ),
                        p(
                            "through",
                            "boolean",
                            false,
                            "press: pick behind the selected control, no drag (Alt-click).",
                        ),
                        p(
                            "turn",
                            "boolean",
                            false,
                            "press: turn a root instead of moving it (Shift-drag).",
                        ),
                        p(
                            "double",
                            "boolean",
                            false,
                            "press: a double click, which takes an IK chain from its bone.",
                        ),
                        p(
                            "pick_size",
                            "number",
                            false,
                            "press: the smallest pick half size, level units (default 0).",
                        ),
                        p(
                            "bone_radius",
                            "number",
                            false,
                            "press with double: how near a bone the ray must pass, level units \
                             (default 0.05).",
                        ),
                    ]
                },
                "{ op, hits: [{ control, distance }], picked, chain, selected, gesture: { kind, control } \
                 | null, solved, pushed, cancelled, mode, pose_hash }",
                true,
            ),
            riggraph_gesture as Handler,
        ),
        (
            m(
                "riggraph.panel",
                "riggraph_panel",
                "Press one Rig Graph panel control (the same request the panel's button, toggle or field \
                 makes, applied by the same code) and read the panel's view state. Without `action` it \
                 only reads. Actions: open, new, save (the File row; `path` fills the File field first), \
                 select, show, mode, nudge (the control list and inspector), reset, mirror, \
                 mirror_follow, axis, view (the tool row), time, seed (the source row), preset_save, \
                 preset_apply, preset_delete (the presets row; preset_save's `name` fills the name field \
                 first).",
                &const {
                    [
                        p(
                            "action",
                            "string",
                            false,
                            "open | new | save | select | show | mode | nudge | reset | mirror | \
                             mirror_follow | axis | view | time | seed | preset_save | preset_apply | \
                             preset_delete (absent: read the state only).",
                        ),
                        p(
                            "path",
                            "string",
                            false,
                            "open, new, save: the File field's .riggraph.ron path (open requires it; new \
                             and save keep the field's text without it).",
                        ),
                        p(
                            "control",
                            "string",
                            false,
                            "select, show, mode, nudge: the control's name.",
                        ),
                        p(
                            "on",
                            "boolean",
                            false,
                            "show, mirror_follow: the box's new state.",
                        ),
                        p("mode", "string", false, "mode: \"fk\" or \"ik\"."),
                        p(
                            "direction",
                            "string",
                            false,
                            "nudge: one of the buttons \"-x\", \"+x\", \"-y\", \"+y\", \"-z\", \"+z\" \
                             (a translating control moves 0.05 m, an FK control turns 10° about the axis).",
                        ),
                        p("axis", "string", false, "axis: \"front\" or \"side\" (the view)."),
                        p(
                            "view",
                            "string",
                            false,
                            "view: \"controls\", \"bind\" or \"both\" (what the viewport draws).",
                        ),
                        p(
                            "step",
                            "string",
                            false,
                            "time: \"-\" or \"+\" (Time - / Time +, 0.1 s, never below 0).",
                        ),
                        p(
                            "clip",
                            "string",
                            false,
                            "seed: the preview clip to seed the pose from.",
                        ),
                        p(
                            "name",
                            "string",
                            false,
                            "preset_save (optional, fills the name field), preset_apply, preset_delete: \
                             the preset's name.",
                        ),
                    ]
                },
                "{ open, path, dirty, axis, view, selected, mirror_follow, clip_time, preset_name, hidden, \
                 clips, presets, pose_hash }",
                true,
            ),
            riggraph_panel as Handler,
        ),
    ]
}

/// `F0002` with `data.reason` = `reason`.
fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(INVALID_PARAMS, "F0002", message, PAGE);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

fn panel_error(e: RigPanelError) -> RpcError {
    refused(&e.code, e.message)
}

fn require_open(world: &World) -> Result<(), RpcError> {
    if world
        .get_resource::<RigGraphEditor>()
        .is_some_and(RigGraphEditor::is_open)
    {
        Ok(())
    } else {
        Err(refused(
            "rig_not_open",
            "no Rig Graph document is open: call riggraph.open { path } or { create: true } first",
        ))
    }
}

fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

fn required_str<'a>(params: &'a Value, key: &str) -> Result<&'a str, RpcError> {
    str_param(params, key).ok_or_else(|| refused("bad_setting", format!("`{key}` (a string) is required")))
}

fn vec3(params: &Value, key: &str) -> Result<Option<Vec3>, RpcError> {
    crate::agent_ext::vec3_param(params, key).map_err(|e| refused("bad_setting", e.message))
}

fn quat(params: &Value, key: &str) -> Result<Option<Quat>, RpcError> {
    crate::agent_ext::quat_param(params, key).map_err(|e| refused("bad_setting", e.message))
}

/// A `.riggraph.ron` request path under the editor's one document-path rule (ADR-7388).
fn request_path(world: &World, path: &str) -> Result<std::path::PathBuf, RpcError> {
    if !is_riggraph_path(path) {
        return Err(refused(
            "bad_path",
            format!("{path:?} is not a .riggraph.ron path"),
        ));
    }
    crate::agent_ext::document_request_path(world, "path", path)
        .map_err(|e| refused("path_outside_project", e.message))
}

fn hash_text(hash: Option<u64>) -> Value {
    hash.map_or(Value::Null, |h| json!(format!("{h:016x}")))
}

fn compile_error_json(editor: &RigGraphEditor) -> Value {
    editor.compile_error.as_ref().map_or(
        Value::Null,
        |(code, message)| json!({ "code": code, "message": message }),
    )
}

fn counts(doc: Option<&RigGraphDocument>) -> Value {
    doc.map_or(Value::Null, |d| {
        json!({
            "controls": d.controls.len(),
            "chains": d.chains.len(),
            "constraints": d.constraints.len(),
            "presets": d.poses.len(),
        })
    })
}

/// The skeleton `rig` names. "demo" is refused while the Animation editor has a rig loaded: the
/// panel's clip seeds and previews follow that rig.
fn chosen_rig(world: &World, rig: Option<&str>) -> Result<(String, Arc<Skeleton>), RpcError> {
    match rig.unwrap_or("selected") {
        "selected" => Ok(preview_skeleton(world)),
        "demo" => {
            let loaded = world
                .get_resource::<crate::anim::AnimEditor>()
                .is_some_and(|e| e.rig.is_some());
            if loaded {
                return Err(refused(
                    "bad_setting",
                    "the Animation editor has a rig loaded; the Rig Graph poses that rig (rig: \"selected\")",
                ));
            }
            Ok(preview_skeleton(world))
        }
        other => Err(refused(
            "bad_setting",
            format!(
                "rig {other:?} is not \"selected\" or \"demo\" (load a glTF rig with editor.anim_rig, then use \"selected\")"
            ),
        )),
    }
}

fn riggraph_open(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let create = params.get("create").and_then(Value::as_bool).unwrap_or(false);
    let path = str_param(params, "path")
        .map(|p| request_path(world, p))
        .transpose()?;
    let rig = chosen_rig(world, str_param(params, "rig"))?;
    let clips: Vec<String> = preview_clips(world).iter().map(|c| c.name.clone()).collect();
    if create {
        let mut editor = editor_mut(world);
        editor.new_document(path, rig);
        editor.clips = clips;
    } else {
        let path = path.ok_or_else(|| refused("bad_path", "`path` is required unless `create: true`"))?;
        let text = std::fs::read_to_string(&path)
            .map_err(|e| refused("open_failed", format!("cannot read {}: {e}", path.display())))?;
        let mut editor = editor_mut(world);
        editor
            .open_text(&text, Some(path.clone()), rig)
            .map_err(panel_error)?;
        editor.clips = clips;
        editor.ui.path = path.display().to_string();
    }
    let editor = world.resource::<RigGraphEditor>();
    Ok(json!({
        "path": editor.path.as_ref().map(|p| p.display().to_string()),
        "skeleton": editor.rig_name,
        "joints": editor.skeleton.as_ref().map_or(0, |s| s.len()),
        "valid": editor.compile_error.is_none(),
        "error": compile_error_json(editor),
        "counts": counts(editor.doc.as_ref()),
        "pose_hash": hash_text(editor.pose_hash()),
        "dirty": editor.dirty(),
    }))
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn controls_json(editor: &RigGraphEditor) -> Value {
    let Some(doc) = editor.doc.as_ref() else {
        return json!([]);
    };
    json!(
        doc.controls
            .iter()
            .enumerate()
            .map(|(index, control)| {
                let mut v = to_value(control);
                if let Some(map) = v.as_object_mut() {
                    map.insert("index".into(), json!(index));
                    map.insert(
                        "target".into(),
                        json!(editor.targets.get(index).copied().flatten().map(|v| v.to_array())),
                    );
                    map.insert(
                        "position".into(),
                        json!(editor.widget_position(index).map(|v| v.to_array())),
                    );
                    map.insert("translates".into(), json!(editor.translates(index)));
                    map.insert(
                        "hidden".into(),
                        json!(editor.ui.hidden.get(index).copied().unwrap_or(false)),
                    );
                }
                v
            })
            .collect::<Vec<_>>()
    )
}

fn presets_json(doc: &RigGraphDocument) -> Value {
    json!(
        doc.poses
            .iter()
            .map(|p| json!({ "name": p.name, "source": to_value(&p.source), "joints": p.joints.len() }))
            .collect::<Vec<_>>()
    )
}

fn riggraph_state(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let editor = world.resource::<RigGraphEditor>();
    let Some(doc) = editor.doc.as_ref() else {
        return Err(refused("rig_not_open", "no Rig Graph document is open"));
    };
    let mut out = json!({
        "path": editor.path.as_ref().map(|p| p.display().to_string()),
        "dirty": editor.dirty(),
        "revision": editor.revision,
        "skeleton": editor.rig_name,
        "valid": editor.compile_error.is_none(),
        "error": compile_error_json(editor),
        "mirror": to_value(&doc.mirror),
        "mirror_follow": editor.mirror_follow,
        "controls": controls_json(editor),
        "chains": to_value(&doc.chains),
        "constraints": to_value(&doc.constraints),
        "presets": presets_json(doc),
        "source": editor.source.as_ref().map_or(json!("Bind"), to_value),
        "pose_hash": hash_text(editor.pose_hash()),
        "selected": editor
            .selected
            .and_then(|i| doc.controls.get(i))
            .map(|c| c.name.clone()),
    });
    if params.get("joints").and_then(Value::as_bool).unwrap_or(false)
        && let Some(skeleton) = editor.skeleton.as_ref()
    {
        out["joints"] = json!(
            skeleton
                .joint_names
                .iter()
                .enumerate()
                .map(|(i, name)| json!({
                    "name": name,
                    "parent": skeleton.parent_of(i).and_then(|p| skeleton.joint_names.get(p)),
                }))
                .collect::<Vec<_>>()
        );
    }
    Ok(out)
}

/// Applies `edit` to a copy of the open document and installs it when it still loads (the
/// format's `validate()`) and, if the document compiled before, still compiles against the rig.
/// Nothing changes on a refusal. `rename` keeps a renamed control's target. One undo entry.
fn edit_document(
    world: &mut World,
    label: &str,
    rename: Option<(&str, &str)>,
    edit: impl FnOnce(&mut RigGraphDocument) -> Result<(), RpcError>,
) -> Result<(), RpcError> {
    require_open(world)?;
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let Some(before) = editor.snapshot() else {
            return Err(refused("rig_not_open", "no Rig Graph document is open"));
        };
        let mut doc = before.doc.clone();
        edit(&mut doc)?;
        doc.validate().map_err(|e| refused(e.code(), e.to_string()))?;
        if doc == before.doc {
            return Ok(());
        }
        if editor.compile_error.is_none()
            && let Some(skeleton) = editor.skeleton.as_ref()
        {
            doc.compile(skeleton)
                .map_err(|e| refused(e.code(), e.to_string()))?;
        }
        // Targets follow their control by name.
        let old_name = |name: &str| match rename {
            Some((from, to)) if name == to => from.to_string(),
            _ => name.to_string(),
        };
        let targets = doc
            .controls
            .iter()
            .map(|c| {
                let name = old_name(&c.name);
                before
                    .doc
                    .controls
                    .iter()
                    .position(|o| o.name == name)
                    .and_then(|i| before.targets.get(i).copied().flatten())
            })
            .collect();
        let selected = editor
            .selected
            .and_then(|i| before.doc.controls.get(i))
            .map(|c| c.name.clone());
        let hidden: Vec<String> = before
            .doc
            .controls
            .iter()
            .zip(&editor.ui.hidden)
            .filter(|(_, hidden)| **hidden)
            .map(|(c, _)| new_name_of(&c.name, rename))
            .collect();
        editor.selected = selected
            .map(|s| new_name_of(&s, rename))
            .and_then(|s| doc.controls.iter().position(|c| c.name == s))
            .or_else(|| (!doc.controls.is_empty()).then_some(0));
        editor.ui.hidden = doc.controls.iter().map(|c| hidden.contains(&c.name)).collect();
        editor.targets = targets;
        editor.doc = Some(doc);
        editor.recompile();
        editor.revision += 1;
        before
    };
    commit(world, label, before);
    Ok(())
}

/// The name a control has after `rename`.
fn new_name_of(name: &str, rename: Option<(&str, &str)>) -> String {
    match rename {
        Some((from, to)) if name == from => to.to_string(),
        _ => name.to_string(),
    }
}

fn edited_result(world: &World, key: &str) -> Value {
    let editor = world.resource::<RigGraphEditor>();
    let mut out = json!({
        "revision": editor.revision,
        "valid": editor.compile_error.is_none(),
        "error": compile_error_json(editor),
        "pose_hash": hash_text(editor.pose_hash()),
    });
    out[key] = match key {
        "controls" => controls_json(editor),
        "chains" => to_value(&editor.doc.as_ref().map(|d| &d.chains)),
        _ => to_value(&editor.doc.as_ref().map(|d| &d.constraints)),
    };
    out
}

fn parse_mode(text: &str) -> Result<ControlMode, RpcError> {
    match text.to_ascii_lowercase().as_str() {
        "fk" => Ok(ControlMode::Fk),
        "ik" => Ok(ControlMode::Ik),
        _ => Err(refused(
            "bad_setting",
            format!("mode {text:?} is not \"fk\" or \"ik\""),
        )),
    }
}

/// A control from `name` and the `control` object, defaults filled.
fn new_control(name: &str, fields: &Value) -> Result<RigControl, RpcError> {
    let Some(fields) = fields.as_object() else {
        return Err(refused(
            "invalid_document",
            "`control` must be an object of control fields",
        ));
    };
    let mode = match fields.get("binding") {
        Some(Value::Object(b)) if b.contains_key("IkEffector") || b.contains_key("IkPole") => "Ik",
        _ => "Fk",
    };
    let mut object = Map::new();
    object.insert("shape".into(), json!("Box"));
    object.insert("size".into(), json!(0.05));
    object.insert("mode".into(), json!(mode));
    for (key, value) in fields {
        object.insert(key.clone(), value.clone());
    }
    object.insert("name".into(), json!(name));
    serde_json::from_value(Value::Object(object))
        .map_err(|e| refused("invalid_document", format!("not a v1 control: {e}")))
}

fn find_control(doc: &RigGraphDocument, name: &str) -> Result<usize, RpcError> {
    doc.controls
        .iter()
        .position(|c| c.name == name)
        .ok_or_else(|| refused("unknown_control", format!("no control named {name:?}")))
}

fn riggraph_control(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let op = required_str(params, "op")?;
    match op {
        "add" => {
            let name = required_str(params, "name")?;
            let control = new_control(name, params.get("control").unwrap_or(&Value::Null))?;
            edit_document(world, &format!("add control {name}"), None, |doc| {
                doc.controls.push(control);
                Ok(())
            })?;
        }
        "remove" => {
            let name = required_str(params, "name")?;
            edit_document(world, &format!("remove control {name}"), None, |doc| {
                let index = find_control(doc, name)?;
                doc.controls.remove(index);
                Ok(())
            })?;
        }
        "rename" => {
            let name = required_str(params, "name")?;
            let to = required_str(params, "to")?.trim();
            if to.is_empty() {
                return Err(refused("bad_setting", "`to` must not be empty"));
            }
            edit_document(
                world,
                &format!("rename control {name} to {to}"),
                Some((name, to)),
                |doc| {
                    let index = find_control(doc, name)?;
                    doc.controls[index].name = to.to_string();
                    for c in &mut doc.constraints {
                        if c.on == name {
                            c.on = to.to_string();
                        }
                        let target = match &mut c.kind {
                            ConstraintKind::Point { target }
                            | ConstraintKind::Orient { target }
                            | ConstraintKind::Parent { target }
                            | ConstraintKind::Aim { target, .. } => target,
                        };
                        if target.as_str() == name {
                            *target = to.to_string();
                        }
                    }
                    Ok(())
                },
            )?;
        }
        "set" => {
            let name = required_str(params, "name")?;
            let Some(fields) = params.get("fields").and_then(Value::as_object) else {
                return Err(refused("bad_setting", "`fields` (an object) is required"));
            };
            if fields.contains_key("name") {
                return Err(refused(
                    "bad_setting",
                    "use op \"rename\" to change a control's name",
                ));
            }
            edit_document(world, &format!("set control {name}"), None, |doc| {
                let index = find_control(doc, name)?;
                let mut v = to_value(&doc.controls[index]);
                if let Some(map) = v.as_object_mut() {
                    for (key, value) in fields {
                        map.insert(key.clone(), value.clone());
                    }
                }
                doc.controls[index] = serde_json::from_value(v)
                    .map_err(|e| refused("invalid_document", format!("not a v1 control: {e}")))?;
                Ok(())
            })?;
        }
        "mode" => return control_mode(world, params),
        other => {
            return Err(refused(
                "bad_setting",
                format!("op {other:?} is not add, remove, rename, set or mode"),
            ));
        }
    }
    Ok(edited_result(world, "controls"))
}

/// `riggraph.control { op: "mode" }`: every listed control switched, one undo entry.
fn control_mode(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let mode = parse_mode(required_str(params, "mode")?)?;
    let names: Vec<String> = match params.get("controls") {
        Some(Value::Array(list)) => list
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| refused("bad_setting", "`controls` must be control names"))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(refused("bad_setting", "`controls` must be an array")),
        None => vec![required_str(params, "name")?.to_string()],
    };
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let Some(before) = editor.snapshot() else {
            return Err(refused("rig_not_open", "no Rig Graph document is open"));
        };
        if let Some((code, message)) = &editor.compile_error {
            return Err(refused(
                "invalid_document",
                format!("the rig does not compile ({code}): {message}"),
            ));
        }
        let indices = names
            .iter()
            .map(|n| find_control(&before.doc, n))
            .collect::<Result<Vec<_>, _>>()?;
        for index in indices {
            if let Err(e) = super::switch_mode(editor, index, mode) {
                editor.restore(&before);
                return Err(panel_error(e));
            }
        }
        before
    };
    let label = match mode {
        ControlMode::Fk => "switch to FK",
        ControlMode::Ik => "switch to IK",
    };
    commit(world, label, before);
    Ok(edited_result(world, "controls"))
}

fn parse_solver(text: &str) -> Result<RigSolverKind, RpcError> {
    match text.to_ascii_lowercase().replace('_', "").as_str() {
        "twobone" => Ok(RigSolverKind::TwoBone),
        "fabrik" => Ok(RigSolverKind::Fabrik),
        "ccd" => Ok(RigSolverKind::Ccd),
        _ => Err(refused(
            "bad_setting",
            format!("solver {text:?} is not two_bone, fabrik or ccd"),
        )),
    }
}

/// Writes the optional chain fields present in `params` onto `chain` (null clears).
fn chain_fields(chain: &mut RigChain, params: &Value) -> Result<(), RpcError> {
    if let Some(root) = str_param(params, "root") {
        chain.root = root.to_string();
    }
    if let Some(tip) = str_param(params, "tip") {
        chain.tip = tip.to_string();
    }
    if let Some(solver) = str_param(params, "solver") {
        chain.solver = parse_solver(solver)?;
    }
    match params.get("iterations") {
        None => {}
        Some(Value::Null) => chain.iterations = None,
        Some(v) => {
            let n = v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| refused("bad_setting", "`iterations` must be a whole number"))?;
            chain.iterations = Some(n);
        }
    }
    match params.get("tolerance") {
        None => {}
        Some(Value::Null) => chain.tolerance = None,
        Some(v) => {
            chain.tolerance = Some(
                crate::agent_ext::finite_f32(v, "tolerance")
                    .map_err(|e| refused("bad_setting", e.message))?,
            )
        }
    }
    match params.get("limits") {
        None => {}
        Some(Value::Null) => chain.limits = None,
        Some(v) => {
            chain.limits = Some(
                serde_json::from_value::<ChainLimits>(v.clone())
                    .map_err(|e| refused("bad_setting", format!("`limits`: {e}")))?,
            );
        }
    }
    Ok(())
}

fn riggraph_chain(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let op = required_str(params, "op")?;
    let name = required_str(params, "name")?;
    let find = |doc: &RigGraphDocument| {
        doc.chains
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| refused("unknown_chain", format!("no chain named {name:?}")))
    };
    match op {
        "add" => {
            let mut chain = RigChain {
                name: name.to_string(),
                root: required_str(params, "root")?.to_string(),
                tip: required_str(params, "tip")?.to_string(),
                solver: parse_solver(required_str(params, "solver")?)?,
                iterations: None,
                tolerance: None,
                limits: None,
            };
            chain_fields(&mut chain, params)?;
            edit_document(world, &format!("add chain {name}"), None, |doc| {
                doc.chains.push(chain);
                Ok(())
            })?;
        }
        "remove" => edit_document(world, &format!("remove chain {name}"), None, |doc| {
            let index = find(doc)?;
            doc.chains.remove(index);
            Ok(())
        })?,
        "set" => edit_document(world, &format!("set chain {name}"), None, |doc| {
            let index = find(doc)?;
            chain_fields(&mut doc.chains[index], params)
        })?,
        other => {
            return Err(refused(
                "bad_setting",
                format!("op {other:?} is not add, remove or set"),
            ));
        }
    }
    Ok(edited_result(world, "chains"))
}

/// The constraint kind from `kind`, `target`, `axis` and `up`, over `old` for the fields not given.
fn constraint_kind(params: &Value, old: Option<&ConstraintKind>) -> Result<ConstraintKind, RpcError> {
    let kind = match (str_param(params, "kind"), old) {
        (Some(kind), _) => kind.to_ascii_lowercase(),
        (None, Some(ConstraintKind::Point { .. })) => "point".into(),
        (None, Some(ConstraintKind::Orient { .. })) => "orient".into(),
        (None, Some(ConstraintKind::Parent { .. })) => "parent".into(),
        (None, Some(ConstraintKind::Aim { .. })) => "aim".into(),
        (None, None) => return Err(refused("bad_setting", "`kind` is required")),
    };
    let target = match (str_param(params, "target"), old) {
        (Some(t), _) => t.to_string(),
        (None, Some(old)) => old.target().to_string(),
        (None, None) => return Err(refused("bad_setting", "`target` is required")),
    };
    let (old_axis, old_up) = match old {
        Some(ConstraintKind::Aim { axis, up, .. }) => (*axis, *up),
        _ => (Vec3::NEG_Z, None),
    };
    Ok(match kind.as_str() {
        "point" => ConstraintKind::Point { target },
        "orient" => ConstraintKind::Orient { target },
        "parent" => ConstraintKind::Parent { target },
        "aim" => ConstraintKind::Aim {
            target,
            axis: vec3(params, "axis")?.unwrap_or(old_axis),
            up: match params.get("up") {
                Some(Value::Null) => None,
                Some(_) => vec3(params, "up")?,
                None => old_up,
            },
        },
        other => {
            return Err(refused(
                "bad_setting",
                format!("kind {other:?} is not point, orient, parent or aim"),
            ));
        }
    })
}

fn constraint_fields(c: &mut RigConstraint, params: &Value) -> Result<(), RpcError> {
    if let Some(on) = str_param(params, "on") {
        c.on = on.to_string();
    }
    if let Some(w) = params.get("weight") {
        c.weight =
            crate::agent_ext::finite_f32(w, "weight").map_err(|e| refused("bad_setting", e.message))?;
    }
    if let Some(enabled) = params.get("enabled") {
        c.enabled = enabled
            .as_bool()
            .ok_or_else(|| refused("bad_setting", "`enabled` must be a boolean"))?;
    }
    if let Some(keep) = params.get("maintain_offset") {
        c.maintain_offset = keep
            .as_bool()
            .ok_or_else(|| refused("bad_setting", "`maintain_offset` must be a boolean"))?;
    }
    Ok(())
}

fn riggraph_constraint(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let op = required_str(params, "op")?;
    let name = required_str(params, "name")?;
    let find = |doc: &RigGraphDocument| {
        doc.constraints
            .iter()
            .position(|c| c.name == name)
            .ok_or_else(|| refused("unknown_constraint", format!("no constraint named {name:?}")))
    };
    match op {
        "add" => {
            let mut constraint = RigConstraint {
                name: name.to_string(),
                on: required_str(params, "on")?.to_string(),
                kind: constraint_kind(params, None)?,
                weight: 1.0,
                enabled: true,
                maintain_offset: false,
            };
            constraint_fields(&mut constraint, params)?;
            edit_document(world, &format!("add constraint {name}"), None, |doc| {
                doc.constraints.push(constraint);
                Ok(())
            })?;
        }
        "remove" => edit_document(world, &format!("remove constraint {name}"), None, |doc| {
            let index = find(doc)?;
            doc.constraints.remove(index);
            Ok(())
        })?,
        "set" => edit_document(world, &format!("set constraint {name}"), None, |doc| {
            let index = find(doc)?;
            let c = &mut doc.constraints[index];
            c.kind = constraint_kind(params, Some(&c.kind))?;
            constraint_fields(c, params)
        })?,
        other => {
            return Err(refused(
                "bad_setting",
                format!("op {other:?} is not add, remove or set"),
            ));
        }
    }
    Ok(edited_result(world, "constraints"))
}

fn riggraph_mirror(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let clear = params.get("clear").and_then(Value::as_bool).unwrap_or(false);
    let setup = if clear {
        None
    } else {
        let axis = match required_str(params, "axis")?.to_ascii_lowercase().as_str() {
            "x" => MirrorAxis::X,
            "y" => MirrorAxis::Y,
            "z" => MirrorAxis::Z,
            other => {
                return Err(refused("bad_setting", format!("axis {other:?} is not x, y or z")));
            }
        };
        let pairs = params
            .get("pairs")
            .ok_or_else(|| refused("bad_setting", "`pairs` is required"))
            .and_then(|v| {
                serde_json::from_value::<Vec<(String, String)>>(v.clone()).map_err(|e| {
                    refused(
                        "bad_setting",
                        format!("`pairs` must be [[left, right], ...]: {e}"),
                    )
                })
            })?;
        Some(MirrorSetup { axis, pairs })
    };
    edit_document(world, "set mirror", None, |doc| {
        doc.mirror = setup;
        Ok(())
    })?;
    let editor = world.resource::<RigGraphEditor>();
    Ok(json!({
        "revision": editor.revision,
        "mirror": to_value(&editor.doc.as_ref().and_then(|d| d.mirror.as_ref())),
        "valid": editor.compile_error.is_none(),
        "error": compile_error_json(editor),
    }))
}

fn pose_result(world: &World, joints: Option<&[String]>) -> Result<Value, RpcError> {
    let editor = world.resource::<RigGraphEditor>();
    let mut out = json!({
        "pose_hash": hash_text(editor.pose_hash()),
        "source": editor.source.as_ref().map_or(json!("Bind"), to_value),
    });
    if let (Some(names), Some(skeleton)) = (joints, editor.skeleton.as_ref()) {
        let all: Vec<usize> = if names.is_empty() {
            (0..skeleton.len()).collect()
        } else {
            names
                .iter()
                .map(|n| {
                    skeleton
                        .joint_index(n)
                        .map(|i| i as usize)
                        .ok_or_else(|| refused("unknown_joint", format!("the rig has no joint {n:?}")))
                })
                .collect::<Result<_, _>>()?
        };
        let pose = &editor.pose;
        out["joints"] = json!(
            all.iter()
                .filter(|i| **i < pose.len())
                .map(|&i| json!({
                    "name": skeleton.joint_names[i],
                    "translation": pose.translations[i].to_array(),
                    "rotation": pose.rotations[i].to_array(),
                    "scale": pose.scales[i].to_array(),
                }))
                .collect::<Vec<_>>()
        );
    }
    Ok(out)
}

fn riggraph_pose(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let op = required_str(params, "op")?;
    match op {
        "get" => {
            let names: Vec<String> = match params.get("joints") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::Array(list)) => list
                    .iter()
                    .map(|v| {
                        v.as_str()
                            .map(str::to_string)
                            .ok_or_else(|| refused("bad_setting", "`joints` must be joint names"))
                    })
                    .collect::<Result<_, _>>()?,
                Some(_) => return Err(refused("bad_setting", "`joints` must be an array")),
            };
            return pose_result(world, Some(&names));
        }
        "set" => pose_set(world, params)?,
        "bind" | "reset" => super::reset_pose(world).map_err(panel_error)?,
        "clip" => {
            let clip = required_str(params, "clip")?;
            let time = params
                .get("time")
                .ok_or_else(|| refused("bad_setting", "`time` is required"))
                .and_then(|t| {
                    crate::agent_ext::finite_f32(t, "time").map_err(|e| refused("bad_setting", e.message))
                })?;
            super::seed_clip(world, clip, time).map_err(panel_error)?;
        }
        "mirror" => super::mirror_pose(world).map_err(panel_error)?,
        "preset" => {
            let action = required_str(params, "preset")?;
            let name = required_str(params, "name")?;
            match action {
                "apply" => super::apply_preset(world, name).map_err(panel_error)?,
                "save" => super::save_preset(world, name).map_err(panel_error)?,
                "delete" => super::delete_preset(world, name).map_err(panel_error)?,
                "rename" => {
                    let to = required_str(params, "to")?.trim().to_string();
                    if to.is_empty() {
                        return Err(refused("bad_setting", "`to` must not be empty"));
                    }
                    edit_document(world, &format!("rename preset {name} to {to}"), None, |doc| {
                        let preset =
                            doc.poses.iter_mut().find(|p| p.name == name).ok_or_else(|| {
                                refused("unknown_preset", format!("no preset named {name:?}"))
                            })?;
                        preset.name = to.clone();
                        Ok(())
                    })?;
                }
                other => {
                    return Err(refused(
                        "bad_setting",
                        format!("preset {other:?} is not apply, save, rename or delete"),
                    ));
                }
            }
        }
        "graph" => seed_graph(world, params)?,
        "snapshot" => {
            return Err(refused(
                "bad_setting",
                "pose op \"snapshot\" is not available yet (spec 104 § 9; see the book page's known issues)",
            ));
        }
        other => {
            return Err(refused(
                "bad_setting",
                format!("op {other:?} is not get, set, bind, reset, clip, graph, mirror or preset"),
            ));
        }
    }
    pose_result(world, None)
}

/// `riggraph.pose { op: "graph" }`: seeds the working pose from the Anim Graph preview's evaluation
/// (the open Anim Graph, `editor.anim_preview`'s own evaluator) with `params` set and `advance`
/// seconds stepped at 60 Hz, at the preview's default speed 1.0 whatever the speed slider says (spec
/// 104 § 9: the same inputs give the same seed). The slider keeps its value. One undo entry; the
/// targets clear and the source becomes the bind pose's (a preset stores Bind or Clip only).
fn seed_graph(world: &mut World, params: &Value) -> Result<(), RpcError> {
    let advance = match params.get("advance") {
        None | Some(Value::Null) => 0.0,
        Some(v) => v
            .as_f64()
            .filter(|a| a.is_finite() && (0.0..=60.0).contains(a))
            .ok_or_else(|| refused("bad_setting", "`advance` must be seconds in 0..=60"))?,
    };
    let mut request = json!({ "speed": 1.0, "advance": advance });
    match params.get("params") {
        None | Some(Value::Null) => {}
        Some(Value::Object(values)) => request["params"] = Value::Object(values.clone()),
        Some(_) => return Err(refused("bad_setting", "`params` must be an object {name: value}")),
    }
    let Some(preview) = crate::anim::agent::methods()
        .into_iter()
        .find(|(schema, _)| schema.name == "editor.anim_preview")
        .map(|(_, handler)| handler)
    else {
        return Err(refused("bad_setting", "the Anim Graph preview is not available"));
    };
    let speed = world
        .get_resource::<crate::anim::AnimEditor>()
        .map_or(1.0, |e| e.preview.speed);
    let answer = preview(world, &request);
    if let Some(mut editor) = world.get_resource_mut::<crate::anim::AnimEditor>() {
        editor.preview.speed = speed;
    }
    let answer = answer.map_err(|e| {
        refused(
            "bad_setting",
            format!("the Anim Graph preview refused: {}", e.message),
        )
    })?;
    if let Some(error) = answer.get("error").and_then(Value::as_str) {
        return Err(refused(
            "bad_setting",
            format!("the Anim Graph preview cannot evaluate: {error}"),
        ));
    }
    let pose = world
        .get_resource::<crate::anim::AnimEditor>()
        .map(|e| e.preview.pose.clone())
        .unwrap_or_default();
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let Some(before) = editor.snapshot() else {
            return Err(refused("rig_not_open", "no Rig Graph document is open"));
        };
        let joints = editor.skeleton.as_ref().map_or(0, |s| s.len());
        if pose.len() != joints || pose.is_empty() {
            return Err(refused(
                "bad_setting",
                format!(
                    "the Anim Graph preview posed {} joints; the Rig Graph's rig has {joints} (open the document against the Animation editor's rig)",
                    pose.len()
                ),
            ));
        }
        editor.pose = pose;
        let n = editor.targets.len();
        editor.targets = vec![None; n];
        editor.source = None;
        editor.revision += 1;
        before
    };
    commit(world, "seed from the Anim Graph preview", before);
    Ok(())
}

/// `riggraph.pose { op: "set" }`: one joint's local TRS, one undo entry.
fn pose_set(world: &mut World, params: &Value) -> Result<(), RpcError> {
    let joint = required_str(params, "joint")?;
    let translation = vec3(params, "translation")?;
    let rotation = quat(params, "rotation")?;
    let scale = vec3(params, "scale")?;
    let before = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let Some(before) = editor.snapshot() else {
            return Err(refused("rig_not_open", "no Rig Graph document is open"));
        };
        let Some(index) = editor
            .skeleton
            .as_ref()
            .and_then(|s| s.joint_index(joint))
            .map(|i| i as usize)
            .filter(|i| *i < editor.pose.len())
        else {
            return Err(refused(
                "unknown_joint",
                format!("the rig has no joint {joint:?}"),
            ));
        };
        if translation.is_none_or(|t| t == editor.pose.translations[index])
            && rotation.is_none_or(|r| r == editor.pose.rotations[index])
            && scale.is_none_or(|s| s == editor.pose.scales[index])
        {
            return Ok(());
        }
        if let Some(t) = translation {
            editor.pose.translations[index] = t;
        }
        if let Some(r) = rotation {
            editor.pose.rotations[index] = r;
        }
        if let Some(s) = scale {
            editor.pose.scales[index] = s;
        }
        editor.revision += 1;
        before
    };
    commit(world, &format!("set joint {joint}"), before);
    Ok(())
}

/// The largest distance any joint's model-space position moved between `a` and `b`, meters.
fn largest_move(
    skeleton: &Skeleton,
    a: &regia_animation::pose::Pose,
    b: &regia_animation::pose::Pose,
) -> f32 {
    let ga = skeleton.globals(a, None);
    let gb = skeleton.globals(b, None);
    ga.iter()
        .zip(&gb)
        .map(|(x, y)| x.w_axis.truncate().distance(y.w_axis.truncate()))
        .fold(0.0, |m, d| if d.is_nan() { f32::INFINITY } else { m.max(d) })
}

fn riggraph_solve(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let name = required_str(params, "control")?;
    let translation = vec3(params, "translation")?;
    let rotation = quat(params, "rotation")?;
    let steps = match params.get("steps") {
        None | Some(Value::Null) => 1,
        Some(v) => v
            .as_u64()
            .filter(|n| (1..=MAX_SOLVE_STEPS).contains(n))
            .ok_or_else(|| refused("bad_setting", format!("`steps` must be 1..={MAX_SOLVE_STEPS}")))?,
    };
    let follow = match params.get("mirror_follow") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| refused("bad_setting", "`mirror_follow` must be a boolean"))?,
        ),
    };
    let (before, result) = {
        let mut guard = editor_mut(world);
        let editor = &mut *guard;
        let Some(before) = editor.snapshot() else {
            return Err(refused("rig_not_open", "no Rig Graph document is open"));
        };
        let index = find_control(&before.doc, name)?;
        if let Some((code, message)) = &editor.compile_error {
            return Err(refused(
                "invalid_document",
                format!("the rig does not compile ({code}): {message}"),
            ));
        }
        let translates = editor.translates(index);
        if translates && translation.is_none() {
            return Err(refused(
                "bad_setting",
                format!("{name} moves (IK): pass `translation`"),
            ));
        }
        if !translates && rotation.is_none() {
            return Err(refused(
                "bad_setting",
                format!("{name} turns (FK): pass `rotation`"),
            ));
        }
        let (Some(compiled), Some(skeleton)) = (editor.compiled.as_ref(), editor.skeleton.clone()) else {
            return Err(refused("rig_not_open", "no Rig Graph document is open"));
        };
        let chain = match compiled.controls().get(index).map(|c| c.binding) {
            Some(CompiledBinding::IkEffector { chain } | CompiledBinding::IkPole { chain }) => Some(chain),
            _ => None,
        };
        let (start_rot, start_pos) = match compiled.control_world(index, &editor.pose) {
            Ok((p, r)) => (r, editor.widget_position(index).unwrap_or(p)),
            Err(e) => return Err(refused(e.code(), e.to_string())),
        };
        // Keep observable editor state untouched until every sub-step passes the guard.
        // Scratch is reusable solver storage; it is not part of the document or undo state.
        let mirror_follow = follow.unwrap_or(editor.mirror_follow);
        let mut pose = before.pose.clone();
        let mut report = editor.report.clone();
        let mut residual = None;
        let mut mirrored = Vec::new();
        let mut previous = editor.pose.clone();
        for k in 1..=steps {
            let f = k as f32 / steps as f32;
            let t = translation.map(|t| if k == steps { t } else { start_pos.lerp(t, f) });
            let r = rotation.map(|r| {
                if k == steps {
                    r
                } else {
                    start_rot.slerp(r, f).normalize()
                }
            });
            let inputs = RigInputs {
                controls: vec![ControlInput {
                    control: index,
                    translation: t,
                    rotation: r,
                }],
                mirror_follow,
            };
            // An FK control's input is read against its rest place (a World-space control does not
            // follow its joint), so each FK step solves from the call's start pose, as a panel drag
            // does from the drag's start; an IK target is absolute and each step warm-starts from
            // the step before.
            if !translates {
                pose.clone_from(&before.pose);
            }
            solve_into(compiled, &mut pose, &inputs, &mut editor.scratch, &mut report);
            let moved = largest_move(&skeleton, &previous, &pose);
            if moved > DIVERGED_STEP_M {
                return Err(refused(
                    "solve_diverged",
                    format!(
                        "step {k} of {steps} moved a joint {moved} m (more than {DIVERGED_STEP_M} m); the pose is unchanged: use more steps"
                    ),
                ));
            }
            previous.clone_from(&pose);
            if let Some(chain) = chain
                && let Some(r) = report.residuals.iter().rev().find(|r| r.chain == chain)
            {
                residual = Some(r.residual);
            }
            for c in &report.mirrored_chains {
                if !mirrored.contains(c) {
                    mirrored.push(*c);
                }
            }
        }
        editor.pose = pose;
        editor.report = report;
        editor.mirror_follow = mirror_follow;
        if translates && let Some(slot) = editor.targets.get_mut(index) {
            *slot = translation;
        }
        editor.revision += 1;
        editor.selected = Some(index);
        let moved: Vec<String> = (0..editor.pose.len())
            .filter(|&i| {
                let (a, b) = (&before.pose, &editor.pose);
                a.translations[i].to_array().map(f32::to_bits)
                    != b.translations[i].to_array().map(f32::to_bits)
                    || a.rotations[i].to_array().map(f32::to_bits)
                        != b.rotations[i].to_array().map(f32::to_bits)
                    || a.scales[i].to_array().map(f32::to_bits) != b.scales[i].to_array().map(f32::to_bits)
            })
            .filter_map(|i| skeleton.joint_names.get(i).cloned())
            .collect();
        let chain_names: Vec<String> = editor
            .compiled
            .as_ref()
            .map(|c| {
                mirrored
                    .iter()
                    .filter_map(|i| c.chains().get(*i).map(|ch| ch.name.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let result = json!({
            "pose_hash": hash_text(editor.pose_hash()),
            "moved": moved,
            "residual_m": residual,
            "mirrored_chains": chain_names,
            "steps": steps,
        });
        (before, result)
    };
    commit(world, &format!("solve {name}"), before);
    Ok(result)
}

fn riggraph_save(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let path = str_param(params, "path")
        .map(|p| request_path(world, p))
        .transpose()?;
    let mut editor = editor_mut(world);
    let saved = editor.save(path.as_deref()).map_err(panel_error)?;
    editor.ui.path = saved.display().to_string();
    let bytes = std::fs::metadata(&saved).map_or(0, |m| m.len());
    Ok(json!({
        "path": saved.display().to_string(),
        "bytes": bytes,
        "dirty": editor.dirty(),
    }))
}

fn bool_param(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| refused("bad_setting", format!("`{key}` must be a boolean"))),
    }
}

fn shape_name(shape: regia_animation::rig_graph::ControlShape) -> &'static str {
    use regia_animation::rig_graph::ControlShape;
    match shape {
        ControlShape::Null => "null",
        ControlShape::Box => "box",
        ControlShape::Sphere => "sphere",
        ControlShape::Circle => "circle",
        ControlShape::Arrow => "arrow",
    }
}

fn control_name_of(editor: &RigGraphEditor, control: usize) -> Value {
    editor
        .doc
        .as_ref()
        .and_then(|d| d.controls.get(control))
        .map_or(Value::Null, |c| json!(c.name))
}

fn riggraph_viewport(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let active = bool_param(params, "active")?;
    let place = match params.get("rig_to_world") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let numbers: Option<Vec<f32>> = v
                .as_array()
                .filter(|a| a.len() == 16)
                .and_then(|a| a.iter().map(|n| n.as_f64().map(|x| x as f32)).collect());
            let m = numbers
                .map(|n| regia_core::math::Mat4::from_cols_slice(&n))
                .filter(|m| m.is_finite() && m.determinant().abs() > f32::EPSILON)
                .ok_or_else(|| {
                    refused(
                        "bad_setting",
                        "`rig_to_world` must be 16 finite numbers (column-major) of an invertible matrix",
                    )
                })?;
            Some(m)
        }
    };
    let mut editor = editor_mut(world);
    if let Some(active) = active {
        editor.viewport.active = active;
    }
    if let Some(m) = place {
        editor.viewport.rig_to_world = m;
    }
    let mut list = Vec::new();
    super::viewport::gizmos(&editor, &mut list);
    let gizmos: Vec<Value> = list
        .iter()
        .map(|g| {
            json!({
                "control": control_name_of(&editor, g.control),
                "position": g.position.to_array(),
                "rotation": g.rotation.to_array(),
                "shape": shape_name(g.shape),
                "half_size": g.half_size,
                "handle": g.handle.as_str(),
                "selected": g.selected,
                "partner": g.partner,
            })
        })
        .collect();
    Ok(json!({
        "active": editor.viewport.active,
        "rig_to_world": editor.viewport.rig_to_world.to_cols_array(),
        "gizmos": gizmos,
    }))
}

fn riggraph_pick(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let origin =
        vec3(params, "origin")?.ok_or_else(|| refused("bad_setting", "`origin` [x, y, z] is required"))?;
    let direction = vec3(params, "direction")?
        .filter(|d| d.is_finite() && d.length_squared() > 0.0)
        .ok_or_else(|| refused("bad_setting", "`direction` [x, y, z] (non-zero) is required"))?;
    if !origin.is_finite() {
        return Err(refused("bad_setting", "`origin` must be finite"));
    }
    let through = bool_param(params, "through")?.unwrap_or(false);
    let select = bool_param(params, "select")?.unwrap_or(true);
    let (hits, picked, selected) = if select {
        let (hits, selected) = super::viewport::pick_and_select(world, origin, direction, through);
        let picked = super::viewport::pick_control(&hits, None, false).and(selected);
        (hits, picked, selected)
    } else {
        let editor = editor_mut(world);
        let hits = super::viewport::pick(&editor, origin, direction);
        let picked = super::viewport::pick_control(&hits, editor.selected, through);
        (hits, picked, editor.selected)
    };
    let editor = editor_mut(world);
    Ok(json!({
        "hits": hits
            .iter()
            .map(|h| json!({ "control": control_name_of(&editor, h.control), "distance": h.distance }))
            .collect::<Vec<_>>(),
        "picked": picked.map_or(Value::Null, |c| control_name_of(&editor, c)),
        "selected": selected.map_or(Value::Null, |c| control_name_of(&editor, c)),
    }))
}

fn riggraph_key(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    require_open(world)?;
    let clip = match params.get("clip") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_str()
                .ok_or_else(|| refused("bad_setting", "`clip` must be a string"))?
                .to_string(),
        ),
    };
    let time = match params.get("time") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_f64()
                .map(|t| t as f32)
                .ok_or_else(|| refused("bad_setting", "`time` must be a number of seconds"))?,
        ),
    };
    let all = bool_param(params, "all")?.unwrap_or(false);
    let controls = match params.get("controls") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_array()
                .and_then(|a| {
                    a.iter()
                        .map(|n| n.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>()
                })
                .ok_or_else(|| refused("bad_setting", "`controls` must be an array of names"))?,
        ),
    };
    let joints = match (controls, all) {
        (Some(_), true) => {
            return Err(refused("bad_setting", "pass `controls` or `all`, not both"));
        }
        (Some(names), false) => super::key::KeyJoints::Controls(names),
        (None, true) => super::key::KeyJoints::All,
        (None, false) => super::key::KeyJoints::Changed,
    };
    let report = super::key::key_pose(world, clip.as_deref(), time, joints).map_err(panel_error)?;
    let names = world
        .get_resource::<RigGraphEditor>()
        .and_then(|e| e.skeleton.clone());
    let joint_name = |j: u32| {
        names
            .as_ref()
            .and_then(|s| s.joint_names.get(j as usize).cloned())
            .unwrap_or_else(|| format!("#{j}"))
    };
    let keys: Vec<Value> = report
        .keys
        .iter()
        .map(|k| {
            json!({
                "joint": joint_name(k.joint),
                "translation": k.translation.map(|v| v.to_array()),
                "rotation": k.rotation.map(|q| q.to_array()),
                "scale": k.scale.map(|v| v.to_array()),
            })
        })
        .collect();
    Ok(json!({
        "clip": report.clip,
        "time": report.time,
        "keys": keys,
        "pushed": report.pushed,
    }))
}

fn view_ray(params: &Value) -> Result<super::gesture::ViewRay, RpcError> {
    let origin = vec3(params, "origin")?;
    let direction = vec3(params, "direction")?;
    let (Some(origin), Some(direction)) = (origin, direction) else {
        return Err(refused(
            "bad_setting",
            "`origin` and `direction` [x, y, z] are required",
        ));
    };
    if !origin.is_finite() || !direction.is_finite() || direction.normalize_or_zero() == Vec3::ZERO {
        return Err(refused(
            "bad_setting",
            "`origin` must be finite and `direction` finite and non-zero",
        ));
    }
    let view_normal = match vec3(params, "view_normal")? {
        None => direction,
        Some(n) if n.is_finite() && n.normalize_or_zero() != Vec3::ZERO => n,
        Some(_) => {
            return Err(refused(
                "bad_setting",
                "`view_normal` must be finite and non-zero",
            ));
        }
    };
    Ok(super::gesture::ViewRay {
        origin,
        direction,
        view_normal,
    })
}

fn number_param(params: &Value, key: &str, default: f32) -> Result<f32, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_f64()
            .map(|x| x as f32)
            .filter(|x| x.is_finite() && *x >= 0.0)
            .ok_or_else(|| refused("bad_setting", format!("`{key}` must be a number >= 0"))),
    }
}

fn riggraph_gesture(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    use super::gesture::{self, PressOptions};
    require_open(world)?;
    let op = required_str(params, "op")?;
    let mut outcome = gesture::PressOutcome::default();
    let mut solved = false;
    let mut pushed = false;
    let mut cancelled = false;
    let mut mode = Value::Null;
    match op {
        "press" => {
            let ray = view_ray(params)?;
            let options = PressOptions {
                through: bool_param(params, "through")?.unwrap_or(false),
                turn: bool_param(params, "turn")?.unwrap_or(false),
                double: bool_param(params, "double")?.unwrap_or(false),
                min_half: number_param(params, "pick_size", 0.0)?,
                bone_radius: number_param(params, "bone_radius", 0.05)?,
            };
            outcome = gesture::press(world, ray, options).map_err(panel_error)?;
        }
        "move" => {
            let ray = view_ray(params)?;
            if world
                .get_resource::<RigGraphEditor>()
                .is_none_or(|e| e.viewport.gesture.is_none())
            {
                return Err(refused(
                    "bad_setting",
                    "no gesture is in progress: press on a control first",
                ));
            }
            solved = gesture::move_to(world, ray);
        }
        "release" => {
            pushed = gesture::release(world);
        }
        "cancel" => {
            cancelled = gesture::cancel(world);
        }
        "toggle_mode" => {
            let m = gesture::toggle_mode(world).map_err(panel_error)?;
            mode = json!(match m {
                regia_animation::rig_graph::ControlMode::Fk => "fk",
                regia_animation::rig_graph::ControlMode::Ik => "ik",
            });
            pushed = true;
        }
        other => {
            return Err(refused(
                "bad_setting",
                format!("`op` {other:?} is not press, move, release, cancel or toggle_mode"),
            ));
        }
    }
    let editor = editor_mut(world);
    let chain = outcome.chain.and_then(|c| {
        editor
            .compiled()
            .and_then(|compiled| compiled.chains().get(c))
            .map(|chain| json!(chain.name))
    });
    let gesture_json = editor.viewport.gesture.map_or(
        Value::Null,
        |g| json!({ "kind": g.kind.as_str(), "control": control_name_of(&editor, g.control) }),
    );
    let hits: Vec<Value> = outcome
        .hits
        .iter()
        .map(|h| json!({ "control": control_name_of(&editor, h.control), "distance": h.distance }))
        .collect();
    Ok(json!({
        "op": op,
        "hits": hits,
        "picked": outcome.picked.map_or(Value::Null, |c| control_name_of(&editor, c)),
        "chain": chain.unwrap_or(Value::Null),
        "selected": editor.selected.map_or(Value::Null, |c| control_name_of(&editor, c)),
        "gesture": gesture_json,
        "solved": solved,
        "pushed": pushed,
        "cancelled": cancelled,
        "mode": mode,
        "pose_hash": hash_text(editor.pose_hash()),
    }))
}

fn view_axis_name(axis: super::panel::ViewAxis) -> &'static str {
    match axis {
        super::panel::ViewAxis::Front => "front",
        super::panel::ViewAxis::Side => "side",
    }
}

fn view_mode_name(mode: super::panel::ViewMode) -> &'static str {
    match mode {
        super::panel::ViewMode::Controls => "controls",
        super::panel::ViewMode::Bind => "bind",
        super::panel::ViewMode::Both => "both",
    }
}

/// The panel's view state, as `riggraph.panel` answers it.
fn panel_state(world: &mut World) -> Value {
    let editor = world.get_resource_or_insert_with(RigGraphEditor::default);
    let names: Vec<String> = editor
        .doc
        .as_ref()
        .map(|d| d.controls.iter().map(|c| c.name.clone()).collect())
        .unwrap_or_default();
    let hidden: Vec<&String> = names
        .iter()
        .enumerate()
        .filter(|(i, _)| editor.ui.is_hidden(*i))
        .map(|(_, n)| n)
        .collect();
    let presets: Vec<&String> = editor
        .doc
        .as_ref()
        .map(|d| d.poses.iter().map(|p| &p.name).collect())
        .unwrap_or_default();
    json!({
        "open": editor.is_open(),
        "path": editor.ui.path,
        "dirty": editor.dirty(),
        "axis": view_axis_name(editor.ui.axis),
        "view": view_mode_name(editor.ui.mode),
        "selected": editor.selected.and_then(|i| names.get(i)),
        "mirror_follow": editor.mirror_follow,
        "clip_time": editor.ui.clip_time,
        "preset_name": editor.ui.preset_name,
        "hidden": hidden,
        "clips": editor.clips,
        "presets": presets,
        "pose_hash": hash_text(editor.pose_hash()),
    })
}

/// The open document's control named by the `control` parameter.
fn panel_control(world: &World, params: &Value) -> Result<usize, RpcError> {
    let name = required_str(params, "control")?;
    let editor = world.resource::<RigGraphEditor>();
    let doc = editor
        .doc
        .as_ref()
        .ok_or_else(|| refused("rig_not_open", "no Rig Graph document is open"))?;
    find_control(doc, name)
}

/// Fills the panel's File field from `path` (checked under the document-path rule) when given.
fn fill_path_field(world: &mut World, params: &Value, required: bool) -> Result<(), RpcError> {
    match str_param(params, "path") {
        Some(path) => {
            request_path(world, path)?;
            editor_mut(world).ui.path = path.to_string();
            Ok(())
        }
        None if required => Err(refused("bad_path", "`path` is required")),
        None => Ok(()),
    }
}

/// The panel request `action` stands for, after the panel fields it names are filled.
fn panel_request(world: &mut World, action: &str, params: &Value) -> Result<super::panel::Request, RpcError> {
    use super::panel::{NUDGES, Request, ViewAxis, ViewMode};
    if !matches!(action, "open" | "new") {
        require_open(world)?;
    }
    let on =
        || bool_param(params, "on")?.ok_or_else(|| refused("bad_setting", "`on` (a boolean) is required"));
    Ok(match action {
        "open" => {
            fill_path_field(world, params, true)?;
            Request::Open
        }
        "new" => {
            fill_path_field(world, params, false)?;
            Request::New
        }
        "save" => {
            fill_path_field(world, params, false)?;
            Request::Save
        }
        "select" => Request::Select(panel_control(world, params)?),
        "show" => {
            let control = panel_control(world, params)?;
            Request::Hide(control, !on()?)
        }
        "mode" => {
            let control = panel_control(world, params)?;
            Request::Mode(control, parse_mode(required_str(params, "mode")?)?)
        }
        "nudge" => {
            let control = panel_control(world, params)?;
            let direction = required_str(params, "direction")?;
            let dir = NUDGES
                .iter()
                .find(|(label, _)| label.eq_ignore_ascii_case(direction))
                .map(|(_, dir)| *dir)
                .ok_or_else(|| {
                    refused(
                        "bad_setting",
                        format!("direction {direction:?} is not -x, +x, -y, +y, -z or +z"),
                    )
                })?;
            let step = super::panel::nudge_step(world.resource::<RigGraphEditor>(), control, dir);
            Request::Nudge(control, step)
        }
        "reset" => Request::Reset,
        "mirror" => Request::Mirror,
        "mirror_follow" => {
            let on = on()?;
            let editor = world.resource::<RigGraphEditor>();
            if !editor.compiled().is_some_and(|c| c.mirror().is_some()) {
                return Err(refused(
                    "bad_mirror",
                    "the rig has no mirror setup, so Mirror follow is off (riggraph.mirror sets one)",
                ));
            }
            Request::MirrorFollow(on)
        }
        "axis" => match required_str(params, "axis")? {
            "front" => Request::Axis(ViewAxis::Front),
            "side" => Request::Axis(ViewAxis::Side),
            other => {
                return Err(refused(
                    "bad_setting",
                    format!("axis {other:?} is not front or side"),
                ));
            }
        },
        "view" => match required_str(params, "view")? {
            "controls" => Request::Mode2(ViewMode::Controls),
            "bind" => Request::Mode2(ViewMode::Bind),
            "both" => Request::Mode2(ViewMode::Both),
            other => {
                return Err(refused(
                    "bad_setting",
                    format!("view {other:?} is not controls, bind or both"),
                ));
            }
        },
        "time" => {
            let forward = match required_str(params, "step")? {
                "+" => true,
                "-" => false,
                other => {
                    return Err(refused(
                        "bad_setting",
                        format!("step {other:?} is not \"-\" or \"+\""),
                    ));
                }
            };
            let time = world.resource::<RigGraphEditor>().ui.clip_time;
            Request::ClipTime(super::panel::stepped_clip_time(time, forward))
        }
        "seed" => Request::SeedClip(required_str(params, "clip")?.to_string()),
        "preset_save" => {
            if let Some(name) = str_param(params, "name") {
                editor_mut(world).ui.preset_name = name.to_string();
            }
            Request::SavePreset
        }
        "preset_apply" => Request::ApplyPreset(required_str(params, "name")?.to_string()),
        "preset_delete" => Request::DeletePreset(required_str(params, "name")?.to_string()),
        other => {
            return Err(refused(
                "bad_setting",
                format!("action {other:?} is not a Rig Graph panel control (see the method's `action`)"),
            ));
        }
    })
}

/// `riggraph.panel`: runs one panel control through [`super::panel::run`], the function the panel
/// applies its own clicks with, then answers the panel's view state.
fn riggraph_panel(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if let Some(action) = str_param(params, "action") {
        let request = panel_request(world, action, params)?;
        super::panel::run(world, request).map_err(panel_error)?;
    } else if params.get("action").is_some_and(|a| !a.is_null()) {
        return Err(refused("bad_setting", "`action` must be a string"));
    }
    Ok(panel_state(world))
}
