// SPDX-License-Identifier: MPL-2.0
//! The pose library over the preview rig's clips (ADR-13590, `book/agents/anim-pose-library.md`):
//! copy a pose, paste it on another frame or character, save it as a named pose, apply a saved
//! pose fully or partly, and mirror left and right.
//!
//! - **Poses are assets** through the open Rig Graph document: a saved pose is one of its named
//!   presets (`RigGraphDocument::poses`, `.riggraph.ron`), so it saves with that document and its
//!   save is one undo entry on the document. No new file format.
//! - **The clipboard** holds one pose (every joint's local TRS, by joint name) copied from a clip
//!   at a time. It is view state: in memory, off the undo stack. Paste matches joints by name, so
//!   a pose copied on one character pastes on another that shares joint names.
//! - **Writing a pose** keys, on each chosen joint, the source transform blended with what the
//!   clip already plays there (`blend` 0 = unchanged, 1 = the source; translation and scale
//!   linear, rotation slerp), through the animation tools' key writer
//!   (`regia_animation::anim_tools::key_joint`). One clip-swap undo entry
//!   ([`ClipKeyEdit`]) per call. Chosen joints: the named controls, else the tool selection
//!   (`AnimViewportTools::selection`), else the highlighted Clip preview joint, else every joint.
//! - **Mirror** maps each target joint to its partner by the mirror setup's name tokens
//!   (`regia_animation::rig_graph::mirror_name`) and reflects the partner's local transform
//!   through the setup's plane (`MirrorAxis::reflect_translation` / `reflect_rotation`, scale
//!   copied). The setup is the one passed in, else the open Rig Graph document's.
//!
//! Joint keys live in the editor session's preview rig, as the tween's do: the clip's source file
//! is not rewritten.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_animation::anim_tools::{
    AnimToolError, TweenKeys, check_key_time, key_joint, tween_rotation, tween_vec3,
};
use regia_animation::rig_graph::{
    JointMirror, MirrorAxis, MirrorSetup, PosePreset, PresetJoint, PresetSource, mirror_name,
};
use regia_animation::skeleton::{LocalBind, Skeleton};
use regia_ecs::prelude::*;

use super::AnimEditor;
use super::viewport_tools::{AnimViewportTools, ClipKeyEdit, control_joints, rig_clip};
use crate::command::{EditorCommand, UndoStack};
use crate::rig_graph_panel::{RigGraphEditor, RigPanelError};

pub(super) mod panel;

/// The `data.reason` codes the pose library adds (besides the animation tools' codes and the Rig
/// Graph codes `rig_not_open`, `unknown_preset`, `duplicate_pose` and `bad_mirror`).
pub const POSE_LIBRARY_ERROR_CODES: [&str; 3] = ["empty_clipboard", "no_mirror_setup", "no_matching_joints"];

/// Why a pose library call was refused. Nothing changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PoseLibraryError {
    /// A lowercase code: one of [`POSE_LIBRARY_ERROR_CODES`], an animation tool code (`no_rig`,
    /// `unknown_clip`, `unknown_control`, `bad_setting`) or a Rig Graph code (`rig_not_open`,
    /// `unknown_preset`, `duplicate_pose`, `unknown_joint`, `bad_mirror`).
    pub code: String,
    /// What went wrong.
    pub message: String,
}

impl PoseLibraryError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PoseLibraryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl From<AnimToolError> for PoseLibraryError {
    fn from(e: AnimToolError) -> Self {
        Self::new(e.code, e.message)
    }
}

impl From<RigPanelError> for PoseLibraryError {
    fn from(e: RigPanelError) -> Self {
        Self {
            code: e.code,
            message: e.message,
        }
    }
}

/// A copied pose: every joint's local transform, by joint name, and where it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct PoseClipboard {
    /// The preview rig's display name it was copied from.
    pub rig: String,
    /// The clip it was copied from.
    pub clip: String,
    /// The time it was copied at, seconds.
    pub time: f32,
    /// Every joint's local transform.
    pub joints: Vec<PresetJoint>,
}

/// The pose library's view state: the clipboard and the last action's status line. Not in a
/// document, not undoable.
#[derive(Resource, Default)]
pub struct PoseLibrary {
    /// The copied pose.
    pub clipboard: Option<PoseClipboard>,
    /// The last action's status line.
    pub toast: String,
}

/// How a pose is written into a clip.
#[derive(Clone, Debug, PartialEq)]
pub struct PoseWrite {
    /// 0 = what the clip already plays, 1 = the source pose; in 0..=1.
    pub blend: f32,
    /// Control names (Rig Graph controls or preview-rig joints). With `None`, uses the tool
    /// selection, then the highlighted Clip preview joint, then all joints.
    pub controls: Option<Vec<String>>,
    /// Mirror the source through this setup (each joint takes its partner's reflected transform).
    pub mirror: Option<MirrorSetup>,
    /// The clip (`None`: the Clip panel's clip).
    pub clip: Option<String>,
    /// The time, seconds (`None`: the Clip panel's playhead).
    pub time: Option<f32>,
}

impl Default for PoseWrite {
    fn default() -> Self {
        Self {
            blend: 1.0,
            controls: None,
            mirror: None,
            clip: None,
            time: None,
        }
    }
}

/// What a pose write did.
#[derive(Clone, Debug, PartialEq)]
pub struct PoseWriteReport {
    /// The clip keyed.
    pub clip: String,
    /// The key time, seconds.
    pub time: f32,
    /// The blend used.
    pub blend: f32,
    /// Whether the source was mirrored.
    pub mirrored: bool,
    /// The keys written, one entry per joint that gained at least one key, in joint order.
    pub keys: Vec<TweenKeys>,
    /// Chosen joints the source pose has no joint for (by name), in joint order.
    pub unmatched: Vec<String>,
    /// Whether an undo entry was pushed (`false` when every chosen joint already matched).
    pub pushed: bool,
}

fn err(code: &str, message: impl Into<String>) -> PoseLibraryError {
    PoseLibraryError::new(code, message)
}

fn playhead(world: &World) -> f32 {
    world.get_resource::<AnimEditor>().map_or(0.0, |e| e.ui.scrub)
}

/// The pose clip `clip` plays at `time` over the bind pose, as named joints.
fn sample_joints(
    skeleton: &Skeleton,
    clip: &regia_animation::clip::AnimationClip,
    time: f32,
) -> Vec<PresetJoint> {
    let mut pose = skeleton.bind_pose_pose();
    clip.sample_pose(time, &mut pose);
    PosePreset::capture("", PresetSource::Bind, skeleton, &pose).joints
}

/// The chosen joints in skeleton order.
fn chosen_joints(
    world: &World,
    skeleton: &Skeleton,
    controls: Option<&[String]>,
) -> Result<Vec<u32>, PoseLibraryError> {
    let names = match controls {
        Some([]) => {
            return Err(err(
                "bad_setting",
                "`controls` is empty: name at least one control, or leave it out",
            ));
        }
        Some(names) => names,
        None => world
            .get_resource::<AnimViewportTools>()
            .map(|t| t.selection.as_slice())
            .unwrap_or_default(),
    };
    if names.is_empty() {
        if let Some(joint) = world
            .get_resource::<AnimEditor>()
            .and_then(|e| e.ui.selected_joint)
            .filter(|&joint| (joint as usize) < skeleton.len())
        {
            return Ok(vec![joint]);
        }
        return Ok((0..skeleton.len() as u32).collect());
    }
    let mut out: Vec<u32> = Vec::new();
    for name in names {
        for j in control_joints(world, skeleton, name)? {
            if !out.contains(&j) {
                out.push(j);
            }
        }
    }
    out.sort_unstable();
    Ok(out)
}

/// Keys `source` (by joint name) into the preview rig's clip per `write`, labeled `label`.
fn write_pose(
    world: &mut World,
    source: &[PresetJoint],
    write: &PoseWrite,
    label: &str,
) -> Result<PoseWriteReport, PoseLibraryError> {
    let blend = write.blend;
    if !(0.0..=1.0).contains(&blend) {
        return Err(err("bad_setting", format!("blend {blend} is not in 0..=1")));
    }
    let time = write.time.unwrap_or_else(|| playhead(world));
    let (_, rig_source, skeleton, before) = rig_clip(world, write.clip.as_deref())?;
    check_key_time(time, before.duration)?;
    if let Some(setup) = &write.mirror {
        JointMirror::new(&skeleton, setup).map_err(|e| err(e.code(), e.to_string()))?;
    }
    let chosen = chosen_joints(world, &skeleton, write.controls.as_deref())?;
    let by_name: BTreeMap<&str, &PresetJoint> = source.iter().map(|j| (j.joint.as_str(), j)).collect();
    let mut sampled = skeleton.bind_pose_pose();
    before.sample_pose(time, &mut sampled);
    let mut after = (*before).clone();
    let mut keys = Vec::new();
    let mut unmatched = Vec::new();
    let mut matched = 0usize;
    for joint in chosen {
        let j = joint as usize;
        let (Some(name), Some(bind), Some(&t0), Some(&r0), Some(&s0)) = (
            skeleton.joint_names.get(j),
            skeleton.bind_pose.get(j),
            sampled.translations.get(j),
            sampled.rotations.get(j),
            sampled.scales.get(j),
        ) else {
            continue;
        };
        let from = match &write.mirror {
            Some(setup) => mirror_name(name, &setup.pairs),
            None => name.clone(),
        };
        let Some(src) = by_name.get(from.as_str()) else {
            unmatched.push(name.clone());
            continue;
        };
        matched += 1;
        let (translation, rotation) = match &write.mirror {
            Some(setup) => (
                setup.axis.reflect_translation(src.translation),
                setup.axis.reflect_rotation(src.rotation),
            ),
            None => (src.translation, src.rotation),
        };
        let value = if blend == 0.0 {
            LocalBind {
                translation: t0,
                rotation: r0,
                scale: s0,
            }
        } else if blend == 1.0 {
            LocalBind {
                translation,
                rotation,
                scale: src.scale,
            }
        } else {
            LocalBind {
                translation: tween_vec3(t0, translation, blend),
                rotation: tween_rotation(r0, rotation, blend),
                scale: tween_vec3(s0, src.scale, blend),
            }
        };
        let written = key_joint(&mut after, joint, time, &value, bind)?;
        if written.any() {
            keys.push(written);
        }
    }
    let clip = before.name.clone();
    if matched == 0 && !unmatched.is_empty() {
        return Err(err(
            "no_matching_joints",
            "the pose names none of the chosen joints of the preview rig",
        ));
    }
    let pushed = !keys.is_empty();
    if pushed {
        let mut command = ClipKeyEdit::new(
            format!("{label} on {clip} at {time} s"),
            rig_source,
            clip.clone(),
            before,
            Arc::new(after),
        );
        command.apply_or_unwind(world);
        world
            .get_resource_or_insert_with(UndoStack::new)
            .push(Box::new(command));
    }
    Ok(PoseWriteReport {
        clip,
        time,
        blend,
        mirrored: write.mirror.is_some(),
        keys,
        unmatched,
        pushed,
    })
}

/// Copies the pose clip `clip` (the Clip panel's clip when `None`) plays at `time` (the playhead
/// when `None`) to the clipboard: every joint. View state only.
///
/// # Errors
///
/// `no_rig`, `bad_setting` (no clip, a time outside the clip), `unknown_clip`.
pub fn copy_pose(
    world: &mut World,
    clip: Option<&str>,
    time: Option<f32>,
) -> Result<PoseClipboard, PoseLibraryError> {
    let _span = tracing::info_span!(target: "regia_editor", "anim_pose_copy").entered();
    let time = time.unwrap_or_else(|| playhead(world));
    let (rig, _, skeleton, found) = rig_clip(world, clip)?;
    check_key_time(time, found.duration)?;
    let copied = PoseClipboard {
        rig,
        clip: found.name.clone(),
        time,
        joints: sample_joints(&skeleton, &found, time),
    };
    let mut library = world.get_resource_or_insert_with(PoseLibrary::default);
    library.toast = tr!(
        "ed-anim-pose-copied",
        "Copied pose from { $clip } at { $time } s",
        clip = copied.clip,
        time = format_args!("{time:.3}")
    );
    library.clipboard = Some(copied.clone());
    Ok(copied)
}

/// Pastes the clipboard's pose per `write`. One undo entry when any key is written.
///
/// # Errors
///
/// `empty_clipboard`; then as [`apply_pose`] (besides `rig_not_open` and `unknown_preset`).
pub fn paste_pose(world: &mut World, write: &PoseWrite) -> Result<PoseWriteReport, PoseLibraryError> {
    let _span = tracing::info_span!(target: "regia_editor", "anim_pose_paste").entered();
    let source = world
        .get_resource::<PoseLibrary>()
        .and_then(|l| l.clipboard.as_ref())
        .map(|c| c.joints.clone())
        .ok_or_else(|| err("empty_clipboard", "nothing copied: copy a pose first"))?;
    let report = write_pose(world, &source, write, "paste pose")?;
    toast(world, &report, tr!("ed-anim-pose-pasted", "Pasted pose"));
    Ok(report)
}

/// Saves the pose clip `clip` plays at `time` as preset `name` of the open Rig Graph document
/// (every joint, source `Clip { clip, time }`). One undo entry; the document becomes dirty.
///
/// # Errors
///
/// `rig_not_open`; `no_rig`, `bad_setting` (no clip, a time outside the clip, an empty name),
/// `unknown_clip`; `duplicate_pose`; `unknown_joint` (or another Rig Graph compile error) when
/// the preview rig's joints do not compile against the open Rig Graph document's skeleton.
pub fn save_pose(
    world: &mut World,
    name: &str,
    clip: Option<&str>,
    time: Option<f32>,
) -> Result<PosePreset, PoseLibraryError> {
    let _span = tracing::info_span!(target: "regia_editor", "anim_pose_save").entered();
    if !world
        .get_resource::<RigGraphEditor>()
        .is_some_and(RigGraphEditor::is_open)
    {
        return Err(err(
            "rig_not_open",
            "saved poses live in a Rig Graph document: open or create one first",
        ));
    }
    let time = time.unwrap_or_else(|| playhead(world));
    let (_, _, skeleton, found) = rig_clip(world, clip)?;
    check_key_time(time, found.duration)?;
    let mut pose = skeleton.bind_pose_pose();
    found.sample_pose(time, &mut pose);
    let preset = PosePreset::capture(
        name.trim(),
        PresetSource::Clip {
            clip: found.name.clone(),
            time,
        },
        &skeleton,
        &pose,
    );
    crate::rig_graph_panel::add_preset(world, preset.clone())?;
    world.get_resource_or_insert_with(PoseLibrary::default).toast = tr!(
        "ed-anim-pose-saved",
        "Saved pose { $name } in the Rig Graph",
        name = preset.name
    );
    Ok(preset)
}

/// Applies saved pose `name` (a preset of the open Rig Graph document) per `write`. One undo
/// entry when any key is written.
///
/// # Errors
///
/// `rig_not_open`, `unknown_preset`; `bad_setting` (blend, time, no clip, empty controls),
/// `no_rig`, `unknown_clip`, `unknown_control`; `bad_mirror` when `write.mirror` does not pair the
/// preview rig's joints; `no_matching_joints` when the pose names none of the preview rig's joints.
pub fn apply_pose(
    world: &mut World,
    name: &str,
    write: &PoseWrite,
) -> Result<PoseWriteReport, PoseLibraryError> {
    let _span = tracing::info_span!(target: "regia_editor", "anim_pose_apply").entered();
    let preset = {
        let doc = world
            .get_resource::<RigGraphEditor>()
            .and_then(|e| e.doc.as_ref())
            .ok_or_else(|| {
                err(
                    "rig_not_open",
                    "saved poses live in a Rig Graph document: open one first",
                )
            })?;
        doc.poses
            .iter()
            .find(|p| p.name == name)
            .or_else(|| {
                let trimmed = name.trim();
                if trimmed == name {
                    None
                } else {
                    doc.poses.iter().find(|p| p.name == trimmed)
                }
            })
            .ok_or_else(|| err("unknown_preset", format!("no saved pose named {name:?}")))?
    };
    let name = preset.name.clone();
    let source = preset.joints.clone();
    let report = write_pose(world, &source, write, &format!("apply pose {name}"))?;
    toast(
        world,
        &report,
        tr!("ed-anim-pose-applied", "Applied pose { $name }", name = name),
    );
    Ok(report)
}

/// Mirrors the pose clip `write.clip` plays at `write.time` onto the chosen joints: each takes its
/// partner's reflected transform, blended by `write.blend`. The mirror setup is `write.mirror`,
/// else the open Rig Graph document's; it must pair the preview rig's joints consistently. One
/// undo entry when any key is written.
///
/// # Errors
///
/// `no_mirror_setup`; `bad_mirror` (the setup does not pair the preview rig's joints); then as
/// [`apply_pose`] (besides `rig_not_open` and `unknown_preset`).
pub fn mirror_pose(world: &mut World, write: &PoseWrite) -> Result<PoseWriteReport, PoseLibraryError> {
    let _span = tracing::info_span!(target: "regia_editor", "anim_pose_mirror").entered();
    let setup = match &write.mirror {
        Some(setup) => setup.clone(),
        None => document_mirror(world)?,
    };
    let time = write.time.unwrap_or_else(|| playhead(world));
    let (_, _, skeleton, found) = rig_clip(world, write.clip.as_deref())?;
    check_key_time(time, found.duration)?;
    JointMirror::new(&skeleton, &setup).map_err(|e| err(e.code(), e.to_string()))?;
    let source = sample_joints(&skeleton, &found, time);
    let write = PoseWrite {
        mirror: Some(setup),
        time: Some(time),
        clip: Some(found.name.clone()),
        ..write.clone()
    };
    let report = write_pose(world, &source, &write, "mirror pose")?;
    toast(world, &report, tr!("ed-anim-pose-mirrored", "Mirrored pose"));
    Ok(report)
}

/// The open Rig Graph document's mirror setup.
///
/// # Errors
///
/// `no_mirror_setup` when no document is open or it has none.
pub fn document_mirror(world: &World) -> Result<MirrorSetup, PoseLibraryError> {
    world
        .get_resource::<RigGraphEditor>()
        .and_then(|e| e.doc.as_ref())
        .and_then(|d| d.mirror.clone())
        .ok_or_else(|| {
            err(
                "no_mirror_setup",
                "no mirror setup: pass `pairs` (and `axis`), or give the open Rig Graph document one",
            )
        })
}

/// The open Rig Graph document's saved poses (empty when none is open).
#[must_use]
pub fn list_poses(world: &World) -> Vec<PosePreset> {
    world
        .get_resource::<RigGraphEditor>()
        .and_then(|e| e.doc.as_ref())
        .map(|d| d.poses.clone())
        .unwrap_or_default()
}

fn toast(world: &mut World, report: &PoseWriteReport, action: String) {
    let summary = tr!(
        "ed-anim-pose-write-summary",
        "{ $action } · { $count ->\n    [one] { $count } joint\n   *[other] { $count } joints\n} keyed in { $clip } at { $time } s",
        action = action,
        count = report.keys.len(),
        clip = report.clip,
        time = format_args!("{:.3}", report.time)
    );
    world.get_resource_or_insert_with(PoseLibrary::default).toast = if report.unmatched.is_empty() {
        summary
    } else {
        tr!(
            "ed-anim-pose-unmatched-summary",
            "{ $summary } · { $count ->\n    [one] { $count } joint\n   *[other] { $count } joints\n} without a match",
            summary = summary,
            count = report.unmatched.len()
        )
    };
}

// ---- agent methods --------------------------------------------------------------------------

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

const PAGE: &str = "see book/agents/anim-pose-library.md";

const fn p(name: &'static str, kind: &'static str, required: bool, description: &'static str) -> ParamSchema {
    ParamSchema {
        name,
        kind,
        required,
        description,
    }
}

/// The pose library method with its handler.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.anim_pose",
            tool: "anim_pose",
            description: "Pose library on the preview rig's clips (ADR-13590): copy the pose at a time to the \
                          clipboard, paste it on another time or character (joints matched by name), save it as a \
                          named pose of the open Rig Graph document, apply a saved pose, or mirror left and right. \
                          A write keys the chosen joints (controls, else the tool selection, else the highlighted \
                          Clip preview joint, else all) blended by \
                          `blend` with what the clip plays there; one undo entry.",
            params: &const {
                [
                    p(
                        "action",
                        "string",
                        true,
                        "\"copy\", \"paste\", \"save\", \"apply\", \"mirror\" or \"list\".",
                    ),
                    p("name", "string", false, "The saved pose's name (save, apply)."),
                    p(
                        "blend",
                        "number",
                        false,
                        "0..=1, 0 = unchanged, 1 = the full pose (paste, apply, mirror; default 1).",
                    ),
                    p(
                        "controls",
                        "array",
                        false,
                        "Control names to write. Defaults to the tool selection, then the highlighted Clip preview joint, then all joints.",
                    ),
                    p(
                        "mirror",
                        "boolean",
                        false,
                        "Paste or apply the pose mirrored left and right (default false; mirror always mirrors).",
                    ),
                    p(
                        "axis",
                        "string",
                        false,
                        "Mirror plane normal \"x\", \"y\" or \"z\" (default the document's, else \"x\").",
                    ),
                    p(
                        "pairs",
                        "array",
                        false,
                        "Mirror name token pairs, e.g. [[\"_l\", \"_r\"]] (default the open Rig Graph document's mirror setup).",
                    ),
                    p(
                        "clip",
                        "string",
                        false,
                        "Clip name (default: the Clip panel's clip).",
                    ),
                    p(
                        "time",
                        "number",
                        false,
                        "Seconds (default: the Clip panel's playhead).",
                    ),
                ]
            },
            result: "{ action, clip?, time?, blend?, mirrored?, keys?: [{ joint, name, translation, rotation, scale }], \
                     unmatched?: [joint name], pushed?, revision, poses: [{ name, source, joints }], clipboard: \
                     null | { rig, clip, time, joints } }",
            mutating: true,
            permission: Permission::EditScene,
        },
        anim_pose as Handler,
    )]
}

/// `F0002` with `data.reason` = `reason`.
fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::new(INVALID_PARAMS, "F0002", message, PAGE);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
    }
    error
}

fn pose_error(e: PoseLibraryError) -> RpcError {
    refused(&e.code, e.message)
}

fn names_param(params: &Value, name: &str) -> Result<Option<Vec<String>>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .map(Some)
            .ok_or_else(|| refused("bad_setting", format!("`{name}` must be an array of names"))),
        Some(_) => Err(refused(
            "bad_setting",
            format!("`{name}` must be an array of names"),
        )),
    }
}

fn string_param(params: &Value, name: &str) -> Result<Option<String>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(refused("bad_setting", format!("`{name}` must be a string"))),
    }
}

fn number_param(params: &Value, name: &str) -> Result<Option<f32>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(|f| Some(f as f32))
            .ok_or_else(|| refused("bad_setting", format!("`{name}` must be a number"))),
    }
}

fn axis_param(params: &Value) -> Result<Option<MirrorAxis>, RpcError> {
    match params.get("axis") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => match s.to_ascii_lowercase().as_str() {
            "x" => Ok(Some(MirrorAxis::X)),
            "y" => Ok(Some(MirrorAxis::Y)),
            "z" => Ok(Some(MirrorAxis::Z)),
            _ => Err(refused(
                "bad_setting",
                format!("`axis` {s:?} is not \"x\", \"y\" or \"z\""),
            )),
        },
        Some(_) => Err(refused("bad_setting", "`axis` must be \"x\", \"y\" or \"z\"")),
    }
}

fn pairs_param(params: &Value) -> Result<Option<Vec<(String, String)>>, RpcError> {
    let bad = || {
        refused(
            "bad_setting",
            "`pairs` must be an array of [left, right] token pairs",
        )
    };
    match params.get("pairs") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|pair| match pair {
                Value::Array(two) if two.len() == 2 => match (two[0].as_str(), two[1].as_str()) {
                    (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => {
                        Some((a.to_string(), b.to_string()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .map(Some)
            .ok_or_else(bad),
        Some(_) => Err(bad()),
    }
}

/// The mirror setup the params name: `pairs` (with `axis`, default the document's axis, else X),
/// else the document's setup with `axis` overriding its plane.
fn mirror_param(world: &World, params: &Value) -> Result<MirrorSetup, RpcError> {
    let axis = axis_param(params)?;
    let pairs = pairs_param(params)?;
    let document = document_mirror(world);
    match pairs {
        Some(pairs) => Ok(MirrorSetup {
            axis: axis
                .or_else(|| document.as_ref().ok().map(|d| d.axis))
                .unwrap_or(MirrorAxis::X),
            pairs,
        }),
        None => {
            let mut setup = document.map_err(pose_error)?;
            if let Some(axis) = axis {
                setup.axis = axis;
            }
            Ok(setup)
        }
    }
}

fn write_param(world: &World, params: &Value, mirrored: bool) -> Result<PoseWrite, RpcError> {
    let mirror_flag = match params.get("mirror") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(refused("bad_setting", "`mirror` must be true or false")),
    };
    let mirror = if mirrored || mirror_flag {
        Some(mirror_param(world, params)?)
    } else {
        None
    };
    Ok(PoseWrite {
        blend: number_param(params, "blend")?.unwrap_or(1.0),
        controls: names_param(params, "controls")?,
        mirror,
        clip: string_param(params, "clip")?,
        time: number_param(params, "time")?,
    })
}

fn source_json(source: &PresetSource) -> Value {
    match source {
        PresetSource::Bind => json!("bind"),
        PresetSource::Clip { clip, time } => json!({ "clip": clip, "time": time }),
    }
}

fn library_json(world: &World) -> (Value, Value) {
    let poses: Vec<Value> = list_poses(world)
        .iter()
        .map(|p| json!({ "name": p.name, "source": source_json(&p.source), "joints": p.joints.len() }))
        .collect();
    let clipboard = world
        .get_resource::<PoseLibrary>()
        .and_then(|l| l.clipboard.as_ref())
        .map_or(
            Value::Null,
            |c| json!({ "rig": c.rig, "clip": c.clip, "time": c.time, "joints": c.joints.len() }),
        );
    (Value::Array(poses), clipboard)
}

fn report_json(world: &World, report: &PoseWriteReport) -> Value {
    let skeleton = world
        .get_resource::<AnimEditor>()
        .and_then(|e| e.rig.as_ref())
        .map(|r| Arc::clone(&r.skeleton));
    let joint_name = |j: u32| {
        skeleton
            .as_ref()
            .and_then(|s| s.joint_names.get(j as usize).cloned())
            .unwrap_or_default()
    };
    let v3 = |v: Option<regia_core::math::Vec3>| v.map_or(Value::Null, |v| json!([v.x, v.y, v.z]));
    let keys: Vec<Value> = report
        .keys
        .iter()
        .map(|k| {
            json!({
                "joint": k.joint,
                "name": joint_name(k.joint),
                "translation": v3(k.translation),
                "rotation": k.rotation.map_or(Value::Null, |q| json!([q.x, q.y, q.z, q.w])),
                "scale": v3(k.scale),
            })
        })
        .collect();
    json!({
        "clip": report.clip,
        "time": report.time,
        "blend": report.blend,
        "mirrored": report.mirrored,
        "keys": keys,
        "unmatched": report.unmatched,
        "pushed": report.pushed,
    })
}

fn anim_pose(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = params.get("action").and_then(Value::as_str).ok_or_else(|| {
        refused(
            "bad_setting",
            "`action` (copy | paste | save | apply | mirror | list) is required",
        )
    })?;
    let name = || {
        params
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| refused("bad_setting", "`name` (string) is required"))
    };
    let clip = string_param(params, "clip")?;
    let mut out = match action {
        "list" => json!({}),
        "copy" => {
            let time = number_param(params, "time")?;
            let c = copy_pose(world, clip.as_deref(), time).map_err(pose_error)?;
            json!({ "clip": c.clip, "time": c.time })
        }
        "save" => {
            let name = name()?;
            let time = number_param(params, "time")?;
            let preset = save_pose(world, &name, clip.as_deref(), time).map_err(pose_error)?;
            json!({ "name": preset.name, "source": source_json(&preset.source) })
        }
        "paste" => {
            let write = write_param(world, params, false)?;
            let report = paste_pose(world, &write).map_err(pose_error)?;
            report_json(world, &report)
        }
        "apply" => {
            let name = name()?;
            let write = write_param(world, params, false)?;
            let report = apply_pose(world, &name, &write).map_err(pose_error)?;
            report_json(world, &report)
        }
        "mirror" => {
            let write = write_param(world, params, true)?;
            let report = mirror_pose(world, &write).map_err(pose_error)?;
            report_json(world, &report)
        }
        other => {
            return Err(refused(
                "bad_setting",
                format!("unknown action {other:?}: copy | paste | save | apply | mirror | list"),
            ));
        }
    };
    let (poses, clipboard) = library_json(world);
    let revision = world
        .get_resource::<AnimViewportTools>()
        .map_or(0, |t| t.key_revision);
    if let Value::Object(map) = &mut out {
        map.insert("action".into(), json!(action));
        map.insert("revision".into(), json!(revision));
        map.insert("poses".into(), poses);
        map.insert("clipboard".into(), clipboard);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anim::PreviewRig;
    use regia_animation::rig_graph::RigGraphDocument;
    use regia_core::math::{Quat, Vec3};

    #[test]
    fn ani_04_schema_names_the_highlighted_joint_fallback() {
        let methods = methods();
        let schema = &methods[0].0;
        let controls = schema
            .params
            .iter()
            .find(|param| param.name == "controls")
            .map(|param| param.description);
        for text in [Some(schema.description), controls] {
            assert!(
                text.is_some_and(|text| text.contains("highlighted Clip preview joint")),
                "{text:?}"
            );
        }
    }

    fn world_with_demo() -> World {
        let mut world = World::new();
        world.insert_resource(AnimEditor {
            rig: Some(PreviewRig::demo()),
            ..Default::default()
        });
        world
    }

    fn open_doc(world: &mut World, mirror: Option<MirrorSetup>) {
        let mut editor = RigGraphEditor::default();
        editor.doc = Some(RigGraphDocument {
            mirror,
            ..RigGraphDocument::default()
        });
        world.insert_resource(editor);
    }

    fn lr() -> MirrorSetup {
        MirrorSetup {
            axis: MirrorAxis::X,
            pairs: vec![("_l".into(), "_r".into())],
        }
    }

    /// The demo gait clip's name and duration (`Walk`, which animates the legs and arms in antiphase).
    fn demo_clip(world: &World) -> (String, f32) {
        let editor = world.get_resource::<AnimEditor>().expect("editor");
        let clip = editor.rig.as_ref().expect("rig").clip("Walk").expect("Walk clip");
        (clip.name.clone(), clip.duration)
    }

    /// The preview rig's clip `clip` sampled at `time`, by joint name.
    fn sampled(world: &World, clip: &str, time: f32) -> BTreeMap<String, PresetJoint> {
        let editor = world.get_resource::<AnimEditor>().expect("editor");
        let rig = editor.rig.as_ref().expect("rig");
        let found = rig.clip(clip).expect("clip");
        sample_joints(&rig.skeleton, found, time)
            .into_iter()
            .map(|j| (j.joint.clone(), j))
            .collect()
    }

    fn current_clip(world: &World, clip: &str) -> regia_animation::clip::AnimationClip {
        let editor = world.get_resource::<AnimEditor>().expect("editor");
        (**editor.rig.as_ref().and_then(|r| r.clip(clip)).expect("clip")).clone()
    }

    fn near_q(a: Quat, b: Quat) -> bool {
        a.dot(b).abs() > 1.0 - 1e-5
    }

    fn near_v(a: Vec3, b: Vec3) -> bool {
        (a - b).length() < 1e-4
    }

    fn same(a: &PresetJoint, b: &PresetJoint) -> bool {
        near_q(a.rotation, b.rotation) && near_v(a.translation, b.translation) && near_v(a.scale, b.scale)
    }

    fn undo_len(world: &World) -> usize {
        world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
    }

    const CLIP_PANEL_SIZE: [f32; 2] = [1200.0, 1000.0];

    fn clip_panel_key(ctx: &egui::Context, world: &mut World, key: egui::Key) {
        use crate::canvas_keys::test_input::{frame, key as press};
        frame(
            ctx,
            CLIP_PANEL_SIZE,
            vec![press(key, egui::Modifiers::NONE)],
            |ui| {
                super::super::clip_panel::anim_clip_panel(ui, world, None);
            },
        );
    }

    fn focus_pose_widget(ctx: &egui::Context, world: &mut World, label: &str) {
        use crate::canvas_keys::test_input::{focused_name, frame, tab_to};
        let mut draw = |ui: &mut egui::Ui| super::super::clip_panel::anim_clip_panel(ui, world, None);
        let update = frame(ctx, CLIP_PANEL_SIZE, vec![], &mut draw);
        if focused_name(&update).as_deref() != Some(label) {
            tab_to(ctx, CLIP_PANEL_SIZE, label, false, 100, draw);
        }
    }

    #[test]
    fn ani_04_clip_panel_copies_and_pastes_with_keyboard_and_undo() {
        use crate::canvas_keys::test_input::{frame, labels_of};
        let mut world = world_with_demo();
        let ctx = egui::Context::default();
        let source_time = 0.25;
        let target_time = 0.75;
        let source = sampled(&world, "Walk", source_time);
        let before = sampled(&world, "Walk", target_time);
        {
            let mut editor = world.resource_mut::<AnimEditor>();
            editor.ui.clip = Some("Walk".into());
            editor.ui.scrub = source_time;
            editor.ui.selected_joint = Some(0);
        }
        focus_pose_widget(&ctx, &mut world, "Copy pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        assert_eq!(undo_len(&world), 0);
        let library = world.resource::<PoseLibrary>();
        assert_eq!(library.clipboard.as_ref().expect("copied pose").time, source_time);
        assert!(library.toast.starts_with("Copied pose"));

        world.resource_mut::<AnimEditor>().ui.scrub = target_time;
        focus_pose_widget(&ctx, &mut world, "Paste pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        assert_eq!(undo_len(&world), 1);
        let after = sampled(&world, "Walk", target_time);
        assert!(same(&after["root"], &source["root"]));
        assert!(
            after
                .iter()
                .all(|(name, joint)| name == "root" || same(joint, &before[name]))
        );
        let update = frame(&ctx, CLIP_PANEL_SIZE, vec![], |ui| {
            super::super::clip_panel::anim_clip_panel(ui, &mut world, None);
        });
        assert!(
            labels_of(&update, egui::accesskit::Role::Status)
                .iter()
                .any(|label| label.starts_with("Pasted pose"))
        );
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(sampled(&world, "Walk", target_time), before);
    }

    #[test]
    fn ani_04_clip_panel_saves_blends_and_mirrors_with_keyboard() {
        use crate::canvas_keys::test_input::{frame, text};
        let mut world = world_with_demo();
        open_doc(&mut world, Some(lr()));
        let ctx = egui::Context::default();
        let time = 0.25;
        let pose = sampled(&world, "Wave", time);
        let before = sampled(&world, "Idle", time);
        {
            let mut editor = world.resource_mut::<AnimEditor>();
            editor.ui.clip = Some("Wave".into());
            editor.ui.scrub = time;
            editor.ui.selected_joint = Some(6);
        }
        focus_pose_widget(&ctx, &mut world, "Pose name");
        frame(&ctx, CLIP_PANEL_SIZE, vec![text("Raised arm")], |ui| {
            super::super::clip_panel::anim_clip_panel(ui, &mut world, None);
        });
        focus_pose_widget(&ctx, &mut world, "Save pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        assert_eq!(undo_len(&world), 1);
        assert_eq!(list_poses(&world)[0].name, "Raised arm");

        focus_pose_widget(&ctx, &mut world, "Mirror pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        let expected = MirrorAxis::X.reflect_rotation(pose["upperarm_r"].rotation);
        assert!(near_q(
            sampled(&world, "Wave", time)["upperarm_l"].rotation,
            expected
        ));
        assert_eq!(undo_len(&world), 2);

        focus_pose_widget(&ctx, &mut world, "Blend amount");
        clip_panel_key(&ctx, &mut world, egui::Key::ArrowLeft);
        world.resource_mut::<AnimEditor>().ui.selected_joint = Some(9);
        world.resource_mut::<AnimEditor>().ui.clip = Some("Idle".into());
        focus_pose_widget(&ctx, &mut world, "Raised arm");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        focus_pose_widget(&ctx, &mut world, "Apply pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        assert_eq!(undo_len(&world), 3);
        let rotation = sampled(&world, "Idle", time)["upperarm_r"].rotation;
        assert!(!near_q(rotation, before["upperarm_r"].rotation));
        assert!(!near_q(rotation, pose["upperarm_r"].rotation));
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(sampled(&world, "Idle", time), before);

        world.resource_mut::<AnimEditor>().ui.clip = Some("Wave".into());
        focus_pose_widget(&ctx, &mut world, "Copy pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        focus_pose_widget(&ctx, &mut world, "Blend amount");
        clip_panel_key(&ctx, &mut world, egui::Key::ArrowRight);
        focus_pose_widget(&ctx, &mut world, "Mirror pasted pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Space);
        world.resource_mut::<AnimEditor>().ui.clip = Some("Idle".into());
        world.resource_mut::<AnimEditor>().ui.selected_joint = Some(6);
        focus_pose_widget(&ctx, &mut world, "Paste pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        assert_eq!(undo_len(&world), 3);
        assert!(near_q(
            sampled(&world, "Idle", time)["upperarm_l"].rotation,
            expected
        ));
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(sampled(&world, "Idle", time), before);

        assert!(crate::command::undo_world(&mut world));
        assert!(same(
            &sampled(&world, "Wave", time)["upperarm_l"],
            &pose["upperarm_l"]
        ));
        assert!(crate::command::undo_world(&mut world));
        assert!(list_poses(&world).is_empty());
    }

    #[test]
    fn ani_04_clip_panel_reaches_virtualized_poses() {
        use crate::canvas_keys::test_input::{focused_name, frame};
        let mut world = world_with_demo();
        open_doc(&mut world, None);
        let rig = PreviewRig::demo();
        let preset = PosePreset::capture(
            "Pose",
            PresetSource::Bind,
            &rig.skeleton,
            &rig.skeleton.bind_pose_pose(),
        );
        world
            .resource_mut::<RigGraphEditor>()
            .doc
            .as_mut()
            .expect("open rig graph")
            .poses = (0..12)
            .map(|i| PosePreset {
                name: if i == 11 {
                    " Pose 11 ".into()
                } else {
                    format!("Pose {i:02}")
                },
                ..preset.clone()
            })
            .collect();
        world.resource_mut::<AnimEditor>().ui.clip = Some("Wave".into());
        let ctx = egui::Context::default();
        ctx.set_zoom_factor(1.25);
        let first = frame(&ctx, CLIP_PANEL_SIZE, vec![], |ui| {
            super::super::clip_panel::anim_clip_panel(ui, &mut world, None);
        });
        assert!(
            first
                .nodes
                .iter()
                .any(|(_, node)| node.label() == Some("Pose 00"))
        );
        assert!(
            !first
                .nodes
                .iter()
                .any(|(_, node)| node.label().map(str::trim) == Some("Pose 11"))
        );

        focus_pose_widget(&ctx, &mut world, "Pose 00");
        for _ in 1..12 {
            clip_panel_key(&ctx, &mut world, egui::Key::ArrowDown);
            frame(&ctx, CLIP_PANEL_SIZE, vec![], |ui| {
                super::super::clip_panel::anim_clip_panel(ui, &mut world, None);
            });
        }
        let done = frame(&ctx, CLIP_PANEL_SIZE, vec![], |ui| {
            super::super::clip_panel::anim_clip_panel(ui, &mut world, None);
        });
        assert_eq!(focused_name(&done).as_deref().map(str::trim), Some("Pose 11"));
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        focus_pose_widget(&ctx, &mut world, "Apply pose");
        clip_panel_key(&ctx, &mut world, egui::Key::Enter);
        assert_eq!(undo_len(&world), 1);
        assert!(world.resource::<PoseLibrary>().toast.contains("Pose 11"));
    }

    #[test]
    fn pose_library_tool_does_not_collide_with_built_ins() {
        for (method, _) in methods() {
            assert!(
                regia_agent::schema::method_by_tool(method.tool).is_none(),
                "{} is hidden by a built-in MCP tool named {}",
                method.name,
                method.tool
            );
        }
        let theirs: Vec<&str> = super::super::viewport_tools::methods()
            .iter()
            .map(|(m, _)| m.tool)
            .collect();
        assert!(!theirs.contains(&"anim_pose"));
    }

    #[test]
    fn pose_copy_paste_between_frames_keys_the_copied_pose_with_undo() {
        let mut world = world_with_demo();
        let (clip, duration) = demo_clip(&world);
        let (t0, t1) = (duration * 0.1, duration * 0.6);
        let original = current_clip(&world, &clip);
        let copied = copy_pose(&mut world, Some(&clip), Some(t0)).expect("copy");
        assert_eq!(copied.time, t0);
        let entries = undo_len(&world);
        assert_eq!(entries, 0, "copy is view state, off the undo stack");
        let at_t1 = sampled(&world, &clip, t1);
        assert!(
            copied.joints.iter().any(|j| !same(j, &at_t1[&j.joint])),
            "the demo clip moves between the two times"
        );
        let report = paste_pose(
            &mut world,
            &PoseWrite {
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        )
        .expect("paste");
        assert!(report.pushed && !report.keys.is_empty());
        assert!(report.unmatched.is_empty());
        assert_eq!(undo_len(&world), 1, "one undo entry for the whole paste");
        let pasted = sampled(&world, &clip, t1);
        for j in &copied.joints {
            assert!(
                same(j, &pasted[&j.joint]),
                "joint {} carries the copied pose",
                j.joint
            );
        }
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(
            current_clip(&world, &clip),
            original,
            "undo restores the clip exactly"
        );
        assert!(crate::command::redo_world(&mut world));
        let redone = sampled(&world, &clip, t1);
        for j in &copied.joints {
            assert!(same(j, &redone[&j.joint]), "redo re-applies joint {}", j.joint);
        }
    }

    #[test]
    fn pose_paste_partial_blend_lands_between_clip_and_pose() {
        let mut world = world_with_demo();
        let (clip, duration) = demo_clip(&world);
        let (t0, t1) = (duration * 0.1, duration * 0.6);
        let copied = copy_pose(&mut world, Some(&clip), Some(t0)).expect("copy");
        let at_t1 = sampled(&world, &clip, t1);
        paste_pose(
            &mut world,
            &PoseWrite {
                blend: 0.25,
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        )
        .expect("paste");
        let blended = sampled(&world, &clip, t1);
        for j in &copied.joints {
            let was = &at_t1[&j.joint];
            let expect = PresetJoint {
                joint: j.joint.clone(),
                rotation: tween_rotation(was.rotation, j.rotation, 0.25),
                translation: tween_vec3(was.translation, j.translation, 0.25),
                scale: tween_vec3(was.scale, j.scale, 0.25),
            };
            assert!(
                same(&expect, &blended[&j.joint]),
                "joint {} is a quarter of the way",
                j.joint
            );
        }
        let refused = paste_pose(
            &mut world,
            &PoseWrite {
                blend: 1.5,
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        );
        assert_eq!(refused.map_err(|e| e.code), Err("bad_setting".to_string()));
    }

    #[test]
    fn pose_paste_writes_only_the_selected_bones() {
        let mut world = world_with_demo();
        let (clip, duration) = demo_clip(&world);
        let (t0, t1) = (duration * 0.1, duration * 0.6);
        copy_pose(&mut world, Some(&clip), Some(t0)).expect("copy");
        let at_t1 = sampled(&world, &clip, t1);
        world
            .get_resource_or_insert_with(AnimViewportTools::default)
            .selection = vec!["thigh_l".into()];
        let report = paste_pose(
            &mut world,
            &PoseWrite {
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        )
        .expect("paste");
        let skeleton = PreviewRig::demo().skeleton;
        let thigh = skeleton.joint_index("thigh_l").expect("thigh_l");
        assert!(
            report.pushed && !report.keys.is_empty(),
            "the selected bone was actually keyed"
        );
        assert!(
            report.keys.iter().all(|k| k.joint == thigh),
            "only the selected bone is keyed"
        );
        let after = sampled(&world, &clip, t1);
        for (name, joint) in &at_t1 {
            if name != "thigh_l" {
                assert!(same(joint, &after[name]), "unselected joint {name} is unchanged");
            }
        }
        // Explicit controls win over the tool selection.
        let report = paste_pose(
            &mut world,
            &PoseWrite {
                controls: Some(vec!["shin_r".into()]),
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        )
        .expect("paste");
        let shin = skeleton.joint_index("shin_r").expect("shin_r");
        assert!(report.pushed && !report.keys.is_empty());
        assert!(report.keys.iter().all(|k| k.joint == shin));
    }

    #[test]
    fn pose_paste_across_characters_matches_joints_by_name() {
        let mut world = world_with_demo();
        let (clip, duration) = demo_clip(&world);
        let time = duration * 0.5;
        let turned = Quat::from_rotation_z(0.7);
        // A pose from another character sharing one joint name, plus a joint this rig lacks.
        world.insert_resource(PoseLibrary {
            clipboard: Some(PoseClipboard {
                rig: "Other".into(),
                clip: "other".into(),
                time: 0.0,
                joints: vec![
                    PresetJoint {
                        joint: "hand_l".into(),
                        rotation: turned,
                        translation: Vec3::new(0.0, -0.25, 0.0),
                        scale: Vec3::ONE,
                    },
                    PresetJoint {
                        joint: "tail_01".into(),
                        rotation: Quat::IDENTITY,
                        translation: Vec3::ZERO,
                        scale: Vec3::ONE,
                    },
                ],
            }),
            toast: String::new(),
        });
        let report = paste_pose(
            &mut world,
            &PoseWrite {
                clip: Some(clip.clone()),
                time: Some(time),
                ..PoseWrite::default()
            },
        )
        .expect("paste");
        assert!(!report.unmatched.is_empty(), "joints the pose lacks are reported");
        assert!(!report.unmatched.contains(&"hand_l".to_string()));
        let after = sampled(&world, &clip, time);
        assert!(
            near_q(after["hand_l"].rotation, turned),
            "hand_l takes the pasted rotation"
        );
        // A pose naming none of the rig's joints is refused, and nothing changes.
        let entries = undo_len(&world);
        world
            .resource_mut::<PoseLibrary>()
            .clipboard
            .as_mut()
            .expect("clipboard")
            .joints
            .remove(0);
        let refused = paste_pose(
            &mut world,
            &PoseWrite {
                clip: Some(clip.clone()),
                time: Some(time),
                ..PoseWrite::default()
            },
        );
        assert_eq!(refused.map_err(|e| e.code), Err("no_matching_joints".to_string()));
        assert_eq!(undo_len(&world), entries);
    }

    #[test]
    fn pose_mirror_swaps_left_and_right_on_the_selected_bones() {
        let mut world = world_with_demo();
        let (clip, duration) = demo_clip(&world);
        let time = duration * 0.3;
        let before = sampled(&world, &clip, time);
        assert!(
            !same(&before["thigh_l"], &before["thigh_r"]),
            "the demo gait moves the legs apart"
        );
        let refused = mirror_pose(
            &mut world,
            &PoseWrite {
                clip: Some(clip.clone()),
                time: Some(time),
                ..PoseWrite::default()
            },
        );
        assert_eq!(refused.map_err(|e| e.code), Err("no_mirror_setup".to_string()));
        open_doc(&mut world, Some(lr()));
        let report = mirror_pose(
            &mut world,
            &PoseWrite {
                controls: Some(vec!["thigh_l".into(), "thigh_r".into()]),
                clip: Some(clip.clone()),
                time: Some(time),
                ..PoseWrite::default()
            },
        )
        .expect("mirror");
        assert!(report.mirrored && report.pushed);
        assert_eq!(undo_len(&world), 1);
        let after = sampled(&world, &clip, time);
        let axis = MirrorAxis::X;
        for (to, from) in [("thigh_l", "thigh_r"), ("thigh_r", "thigh_l")] {
            assert!(near_q(
                after[to].rotation,
                axis.reflect_rotation(before[from].rotation)
            ));
            assert!(near_v(
                after[to].translation,
                axis.reflect_translation(before[from].translation)
            ));
        }
        assert!(same(&after["shin_l"], &before["shin_l"]), "unselected bones stay");
        assert!(crate::command::undo_world(&mut world));
        let undone = sampled(&world, &clip, time);
        assert!(same(&undone["thigh_l"], &before["thigh_l"]));
        // A setup that pairs a joint with a missing partner is refused.
        let bad = MirrorSetup {
            axis: MirrorAxis::X,
            pairs: vec![("thigh".into(), "tail".into())],
        };
        let refused = mirror_pose(
            &mut world,
            &PoseWrite {
                mirror: Some(bad),
                clip: Some(clip.clone()),
                time: Some(time),
                ..PoseWrite::default()
            },
        );
        assert_eq!(refused.map_err(|e| e.code), Err("bad_mirror".to_string()));
    }

    #[test]
    fn pose_save_and_apply_use_rig_graph_presets_with_undo() {
        let mut world = world_with_demo();
        let (clip, duration) = demo_clip(&world);
        let (t0, t1) = (duration * 0.1, duration * 0.6);
        let refused = save_pose(&mut world, "Contact", Some(&clip), Some(t0));
        assert_eq!(refused.map_err(|e| e.code), Err("rig_not_open".to_string()));
        open_doc(&mut world, None);
        let preset = save_pose(&mut world, "Contact", Some(&clip), Some(t0)).expect("save");
        assert_eq!(
            preset.source,
            PresetSource::Clip {
                clip: clip.clone(),
                time: t0
            }
        );
        assert_eq!(
            list_poses(&world).len(),
            1,
            "the pose is a preset of the document"
        );
        assert_eq!(undo_len(&world), 1, "saving is one undo entry");
        let duplicate = save_pose(&mut world, "Contact", Some(&clip), Some(t1));
        assert_eq!(duplicate.map_err(|e| e.code), Err("duplicate_pose".to_string()));
        let report = apply_pose(
            &mut world,
            "Contact",
            &PoseWrite {
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        )
        .expect("apply");
        assert!(report.pushed);
        let applied = sampled(&world, &clip, t1);
        for j in &preset.joints {
            assert!(
                same(j, &applied[&j.joint]),
                "joint {} carries the saved pose",
                j.joint
            );
        }
        let unknown = apply_pose(&mut world, "Nope", &PoseWrite::default());
        assert_eq!(unknown.map_err(|e| e.code), Err("unknown_preset".to_string()));
        assert!(crate::command::undo_world(&mut world), "undo the apply");
        assert!(crate::command::undo_world(&mut world), "undo the save");
        assert!(list_poses(&world).is_empty(), "undo removes the saved pose");
    }

    #[test]
    fn pose_paste_without_a_copy_is_refused() {
        let mut world = world_with_demo();
        let refused = paste_pose(&mut world, &PoseWrite::default());
        assert_eq!(refused.map_err(|e| e.code), Err("empty_clipboard".to_string()));
        assert_eq!(undo_len(&world), 0);
    }

    #[test]
    fn anim_pose_agent_round_trip() {
        let mut world = world_with_demo();
        let (clip, duration) = demo_clip(&world);
        let (_, handler) = methods()
            .into_iter()
            .find(|(m, _)| m.name == "editor.anim_pose")
            .expect("editor.anim_pose is registered");
        let copied = handler(
            &mut world,
            &json!({ "action": "copy", "clip": clip, "time": duration * 0.1 }),
        )
        .expect("copy");
        assert_eq!(copied["clipboard"]["clip"], json!(clip));
        let pasted = handler(
            &mut world,
            &json!({ "action": "paste", "clip": clip, "time": duration * 0.6, "blend": 0.5,
                     "controls": ["thigh_l"], "mirror": true, "pairs": [["_l", "_r"]], "axis": "x" }),
        )
        .expect("paste");
        assert_eq!(pasted["mirrored"], json!(true));
        assert_eq!(pasted["pushed"], json!(true));
        assert_eq!(pasted["keys"][0]["name"], json!("thigh_l"));
        assert!(pasted["revision"].as_u64().is_some_and(|r| r >= 1));
        let refused = handler(&mut world, &json!({ "action": "apply", "name": "x" })).expect_err("no doc");
        assert_eq!(
            refused.data.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("rig_not_open"))
        );
        let bad = handler(&mut world, &json!({ "action": "dance" })).expect_err("bad action");
        assert_eq!(
            bad.data.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("bad_setting"))
        );
        let listed = handler(&mut world, &json!({ "action": "list" })).expect("list");
        assert_eq!(listed["poses"], json!([]));
        // Save, apply, mirror and list through the agent handler once a Rig Graph document is open.
        open_doc(&mut world, Some(lr()));
        let saved = handler(
            &mut world,
            &json!({ "action": "save", "name": "Stride", "clip": clip, "time": duration * 0.1 }),
        )
        .expect("save");
        assert_eq!(saved["name"], json!("Stride"));
        assert_eq!(saved["poses"][0]["name"], json!("Stride"));
        let applied = handler(
            &mut world,
            &json!({ "action": "apply", "name": "Stride", "clip": clip, "time": duration * 0.7, "blend": 0.5 }),
        )
        .expect("apply");
        assert_eq!(applied["pushed"], json!(true));
        // Leading/trailing whitespace is trimmed identically on save and apply.
        let padded = handler(
            &mut world,
            &json!({ "action": "save", "name": "Contact ", "clip": clip, "time": duration * 0.2 }),
        )
        .expect("save padded name");
        assert_eq!(padded["name"], json!("Contact"));
        let applied_padded = handler(
            &mut world,
            &json!({ "action": "apply", "name": "Contact ", "clip": clip, "time": duration * 0.8 }),
        )
        .expect("apply padded name");
        assert_eq!(applied_padded["pushed"], json!(true));
        let mirrored = handler(
            &mut world,
            &json!({ "action": "mirror", "clip": clip, "time": duration * 0.3, "controls": ["thigh_l", "thigh_r"] }),
        )
        .expect("mirror");
        assert_eq!(mirrored["mirrored"], json!(true));
        let bad_clip =
            handler(&mut world, &json!({ "action": "copy", "clip": 42 })).expect_err("non-string clip");
        assert_eq!(
            bad_clip.data.as_ref().and_then(|d| d.get("reason")),
            Some(&json!("bad_setting"))
        );
    }

    #[test]
    fn pose_noop_blend_empty_controls_empty_name_and_paste_bad_mirror() {
        let mut world = world_with_demo();
        let (clip, duration) = demo_clip(&world);
        let (t0, t1) = (duration * 0.1, duration * 0.6);
        copy_pose(&mut world, Some(&clip), Some(t0)).expect("copy");
        // blend == 0.0 writes nothing and pushes no undo entry.
        let noop = paste_pose(
            &mut world,
            &PoseWrite {
                blend: 0.0,
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        )
        .expect("noop paste");
        assert!(!noop.pushed);
        assert!(noop.keys.is_empty());
        assert_eq!(undo_len(&world), 0);
        // Explicit empty controls list is refused.
        let empty_controls = paste_pose(
            &mut world,
            &PoseWrite {
                controls: Some(Vec::new()),
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        );
        assert_eq!(empty_controls.map_err(|e| e.code), Err("bad_setting".to_string()));
        // Paste with a broken mirror setup refuses bad_mirror.
        let bad_mirror = paste_pose(
            &mut world,
            &PoseWrite {
                mirror: Some(MirrorSetup {
                    axis: MirrorAxis::X,
                    pairs: vec![("thigh".into(), "tail".into())],
                }),
                clip: Some(clip.clone()),
                time: Some(t1),
                ..PoseWrite::default()
            },
        );
        assert_eq!(bad_mirror.map_err(|e| e.code), Err("bad_mirror".to_string()));
        // Save with a whitespace-only name refuses bad_setting.
        open_doc(&mut world, None);
        let blank = save_pose(&mut world, "   ", Some(&clip), Some(t0));
        assert_eq!(blank.map_err(|e| e.code), Err("bad_setting".to_string()));
        assert_eq!(undo_len(&world), 0);
    }

    #[test]
    fn pose_save_refuses_joint_missing_from_rig_graph_skeleton() {
        let mut world = world_with_demo();
        let (demo_clip_name, duration) = demo_clip(&world);
        let mut rig_editor = RigGraphEditor::default();
        rig_editor.new_document(None, crate::rig_graph_panel::preview_skeleton(&world));
        assert!(rig_editor.compile_error.is_none());
        assert!(rig_editor.compiled().is_some());
        world.insert_resource(rig_editor);

        // Saving from the matching demo rig succeeds and keeps the Rig Graph compiled.
        save_pose(
            &mut world,
            "BasePose",
            Some(&demo_clip_name),
            Some(duration * 0.1),
        )
        .expect("matching skeleton save succeeds");
        assert_eq!(list_poses(&world).len(), 1);
        assert_eq!(undo_len(&world), 1);

        // Replace the preview rig with one whose skeleton has a joint the Rig Graph skeleton lacks.
        let extra_skeleton = Arc::new(
            Skeleton::from_local_bind(
                vec!["root".into(), "tail_01".into()],
                vec![None, Some(0)],
                vec![LocalBind::default(), LocalBind::default()],
            )
            .expect("valid test skeleton"),
        );
        let clip = Arc::new(regia_animation::clip::AnimationClip::empty("Idle", 1.0));
        world.resource_mut::<AnimEditor>().rig = Some(PreviewRig {
            name: "Tailed".into(),
            source: crate::anim::RigSource::Demo,
            skeleton: extra_skeleton,
            clips: vec![clip],
        });

        let undo_before = undo_len(&world);
        let poses_before = list_poses(&world);
        let refused = save_pose(&mut world, "TailPose", Some("Idle"), Some(0.25));
        assert_eq!(refused.map_err(|e| e.code), Err("unknown_joint".to_string()));
        assert_eq!(list_poses(&world), poses_before, "poses are unchanged on refusal");
        assert_eq!(
            undo_len(&world),
            undo_before,
            "undo depth is unchanged on refusal"
        );
        let rig_editor = world.resource::<RigGraphEditor>();
        assert!(
            rig_editor.compile_error.is_none(),
            "rig graph compile_error stays None after refusal"
        );
        assert!(
            rig_editor.compiled().is_some(),
            "rig graph remains compiled after refusal"
        );
    }
}
