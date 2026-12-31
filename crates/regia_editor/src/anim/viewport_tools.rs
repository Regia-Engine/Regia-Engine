// SPDX-License-Identifier: MPL-2.0
//! Animator helpers over the preview rig's clips (ADR-11447,
//! `book/agents/anim-viewport-tools.md`): motion trails, the tween (breakdown) key and selection
//! sets.
//!
//! - **Trails** evaluate the preview rig's clip at every frame with
//!   `regia_animation::anim_tools::motion_trails` (exact joint positions, rig space) and keep the
//!   last result in a `TrailCache` keyed by the Animation editor's revision: every key edit, its
//!   undo and its redo bump that revision, so the next request evaluates again. The Rig Graph
//!   viewport draws the trail of the selected control's joint.
//! - **Tween** writes, on each selected control's joints, a key at the current time that blends
//!   the previous and next keys (`anim_tools::tween_joint`): one [`ClipKeyEdit`] undo entry for
//!   the whole call. Joint key edits live in the editor session: the `.animedit.ron` sidecar
//!   (frozen v1) has no joint-key field, so they are not saved (phase B lists the saved form).
//! - **Selection sets** are named, colored lists of control names per preview rig, in memory for
//!   phase A (not saved). A control name is a control of the open Rig Graph document (its driven
//!   joints) or a joint of the preview rig.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Value, json};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_animation::anim_tools::{
    AnimToolError, BoneTrail, SelectionSets, TrailCache, TrailKey, TweenKeys, check_tween, clip_fps,
    resolve_trail_range, tween_joint,
};
use regia_animation::clip::AnimationClip;
use regia_animation::rig_graph::ControlBinding;
use regia_animation::skeleton::Skeleton;
use regia_ecs::prelude::*;

use super::{AnimEditor, RigSource};
use crate::command::{EditorCommand, UndoStack};

/// The `data.reason` codes of the editor's animation tool methods (besides the library's
/// `anim_tools::ANIM_TOOL_ERROR_CODES`).
pub const EDITOR_TOOL_ERROR_CODES: [&str; 4] =
    ["no_rig", "unknown_clip", "unknown_control", "nothing_selected"];

/// The Animation editor's tool state: selection sets per preview rig, the tool selection and the
/// trail cache. View state: not in a document, not undoable.
#[derive(Resource)]
pub struct AnimViewportTools {
    /// Selection sets keyed by the preview rig's display name.
    pub sets: BTreeMap<String, SelectionSets>,
    /// The selected control names (what a tween applies to).
    pub selection: Vec<String>,
    /// Draw the selected control's trail in the Rig Graph viewport.
    pub show_trails: bool,
    /// The tween fraction the panel's slider holds (0 = previous key, 1 = next key).
    pub tween_t: f32,
    /// The last trail result.
    pub cache: TrailCache,
    /// Bumped by every key edit, its undo and its redo.
    pub key_revision: u64,
    /// The last action's status line.
    pub toast: String,
    /// The name field of the panel's new-set row.
    pub new_set_name: String,
}

impl Default for AnimViewportTools {
    fn default() -> Self {
        Self {
            sets: BTreeMap::new(),
            selection: Vec::new(),
            show_trails: true,
            tween_t: 0.5,
            cache: TrailCache::default(),
            key_revision: 0,
            toast: String::new(),
            new_set_name: String::new(),
        }
    }
}

/// A joint key edit on one clip of the preview rig: the clip before and after, restored whole.
pub struct ClipKeyEdit {
    label: String,
    rig: RigSource,
    clip: String,
    before: Arc<AnimationClip>,
    after: Arc<AnimationClip>,
}

impl ClipKeyEdit {
    /// A key edit labeled `label` swapping clip `clip` of the preview rig loaded from `rig` between
    /// `before` and `after`. Nothing changes until it is applied.
    pub(crate) fn new(
        label: String,
        rig: RigSource,
        clip: String,
        before: Arc<AnimationClip>,
        after: Arc<AnimationClip>,
    ) -> Self {
        Self {
            label,
            rig,
            clip,
            before,
            after,
        }
    }

    fn set(world: &mut World, rig: &RigSource, name: &str, clip: &Arc<AnimationClip>) {
        let mut applied = false;
        if let Some(mut editor) = world.get_resource_mut::<AnimEditor>() {
            let editor = &mut *editor;
            if let Some(preview) = editor.rig.as_mut().filter(|r| r.source == *rig)
                && let Some(slot) = preview.clips.iter_mut().find(|c| c.name == name)
            {
                *slot = Arc::clone(clip);
                editor.revision += 1;
                applied = true;
            }
        }
        let mut tools = world.get_resource_or_insert_with(AnimViewportTools::default);
        if applied {
            tools.key_revision += 1;
        } else {
            tools.toast = "that undo step belongs to a preview rig that is no longer loaded".into();
        }
    }
}

impl EditorCommand for ClipKeyEdit {
    fn apply(&mut self, world: &mut World) {
        Self::set(world, &self.rig, &self.clip, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        Self::set(world, &self.rig, &self.clip, &self.before);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        // The preview rig's clips are not the level.
        false
    }

    fn description(&self) -> String {
        format!("Anim keys: {}", self.label)
    }
}

fn err(code: &'static str, message: impl Into<String>) -> AnimToolError {
    AnimToolError::new(code, message)
}

/// The preview rig's display name, skeleton and clip named `clip` (the Clip panel's clip when
/// `None`).
pub(crate) fn rig_clip(
    world: &World,
    clip: Option<&str>,
) -> Result<(String, RigSource, Arc<Skeleton>, Arc<AnimationClip>), AnimToolError> {
    let editor = world
        .get_resource::<AnimEditor>()
        .ok_or_else(|| err("no_rig", "no preview rig is loaded: editor.anim_rig first"))?;
    let rig = editor
        .rig
        .as_ref()
        .ok_or_else(|| err("no_rig", "no preview rig is loaded: editor.anim_rig first"))?;
    let name = clip
        .map(str::to_string)
        .or_else(|| editor.ui.clip.clone())
        .ok_or_else(|| {
            err(
                "bad_setting",
                "no clip: pass `clip` or pick one in the Clip panel",
            )
        })?;
    let found = rig
        .clip(&name)
        .cloned()
        .ok_or_else(|| err("unknown_clip", format!("the preview rig has no clip {name:?}")))?;
    Ok((
        rig.name.clone(),
        rig.source.clone(),
        Arc::clone(&rig.skeleton),
        found,
    ))
}

fn chain_joints(skeleton: &Skeleton, root: &str, tip: &str) -> Option<Vec<u32>> {
    let root = skeleton.joint_index(root)? as usize;
    let mut at = skeleton.joint_index(tip)? as usize;
    let mut out = vec![at as u32];
    while at != root {
        at = skeleton.parent_of(at)?;
        out.push(at as u32);
    }
    out.reverse();
    Some(out)
}

/// The joints control `name` keys: a control of the open Rig Graph document (an FK control's
/// joint; an IK effector's or pole's chain, root to tip), else the preview rig's joint of that
/// name.
///
/// # Errors
///
/// `unknown_control` when neither resolves.
pub fn control_joints(world: &World, skeleton: &Skeleton, name: &str) -> Result<Vec<u32>, AnimToolError> {
    let rig_doc = world
        .get_resource::<crate::rig_graph_panel::RigGraphEditor>()
        .and_then(|e| e.doc.as_ref());
    if let Some(doc) = rig_doc
        && let Some(control) = doc.controls.iter().find(|c| c.name == name)
    {
        let joints = match &control.binding {
            ControlBinding::Fk { joint, .. } => skeleton.joint_index(joint).map(|j| vec![j]),
            ControlBinding::IkEffector { chain } | ControlBinding::IkPole { chain } => doc
                .chains
                .iter()
                .find(|c| c.name == *chain)
                .and_then(|c| chain_joints(skeleton, &c.root, &c.tip)),
        };
        return joints.ok_or_else(|| {
            err(
                "unknown_control",
                format!("Rig Graph control {name:?} binds joints the preview rig lacks"),
            )
        });
    }
    skeleton.joint_index(name).map(|j| vec![j]).ok_or_else(|| {
        err(
            "unknown_control",
            format!("{name:?} is neither a Rig Graph control nor a joint of the preview rig"),
        )
    })
}

/// What [`tween`] did.
#[derive(Clone, Debug, PartialEq)]
pub struct TweenReport {
    /// The clip edited.
    pub clip: String,
    /// The time the keys were written at, seconds.
    pub time: f32,
    /// The fraction used.
    pub t: f32,
    /// The keys written, per joint that had neighbor keys.
    pub keys: Vec<TweenKeys>,
    /// Joints resolved from the controls that had no channel with keys on both sides.
    pub skipped: Vec<u32>,
}

/// The tween: on every joint of `controls` (the tool selection when `None`), writes a key at
/// `time` (the Clip panel's playhead when `None`) on clip `clip` (the Clip panel's clip when
/// `None`) blending the previous and next keys by `t`. With no tool selection, uses the selected
/// Rig Graph control or Clip panel joint. One undo entry.
///
/// # Errors
///
/// `bad_setting` (`t` or `time`, or no clip), `no_rig`, `unknown_clip`, `nothing_selected`,
/// `unknown_control`, `no_neighbor_keys` (no joint had keys on both sides; nothing changed).
pub fn tween(
    world: &mut World,
    t: f32,
    controls: Option<Vec<String>>,
    clip: Option<&str>,
    time: Option<f32>,
) -> Result<TweenReport, AnimToolError> {
    let time = time.unwrap_or_else(|| world.get_resource::<AnimEditor>().map_or(0.0, |e| e.ui.scrub));
    check_tween(time, t)?;
    let (_, source, skeleton, before) = rig_clip(world, clip)?;
    let names = controls.unwrap_or_else(|| {
        let selection = world
            .get_resource::<AnimViewportTools>()
            .map(|tools| tools.selection.clone())
            .unwrap_or_default();
        if selection.is_empty() {
            current_control(world).into_iter().collect()
        } else {
            selection
        }
    });
    if names.is_empty() {
        return Err(err(
            "nothing_selected",
            "no controls selected: pass `controls` or select a set",
        ));
    }
    let mut joints: Vec<u32> = Vec::new();
    for name in &names {
        for j in control_joints(world, &skeleton, name)? {
            if !joints.contains(&j) {
                joints.push(j);
            }
        }
    }
    let mut after = (*before).clone();
    let mut keys = Vec::new();
    let mut skipped = Vec::new();
    for &joint in &joints {
        match tween_joint(&mut after, joint, time, t) {
            Ok(k) => keys.push(k),
            Err(e) if e.code == "no_neighbor_keys" => skipped.push(joint),
            Err(e) => return Err(e),
        }
    }
    if keys.is_empty() {
        return Err(err(
            "no_neighbor_keys",
            format!("none of the selected joints has a key before and after {time} s"),
        ));
    }
    let name = before.name.clone();
    let mut command = ClipKeyEdit {
        label: format!("tween {:.0} % on {name}", t * 100.0),
        rig: source,
        clip: name.clone(),
        before,
        after: Arc::new(after),
    };
    command.apply_or_unwind(world);
    world
        .get_resource_or_insert_with(UndoStack::new)
        .push(Box::new(command));
    Ok(TweenReport {
        clip: name,
        time,
        t,
        keys,
        skipped,
    })
}

/// A trail request's answer.
#[derive(Clone, Debug)]
pub struct EditorTrail {
    /// The clip evaluated.
    pub clip: String,
    /// The frame rate.
    pub fps: f32,
    /// First frame.
    pub from: u32,
    /// Last frame.
    pub to: u32,
    /// One trail per joint, in request order (rig space).
    pub trails: Arc<Vec<BoneTrail>>,
}

/// The trails of `joints` (names of the preview rig) over clip `clip` (the Clip panel's clip
/// when `None`), frames `from` (default 0) to `to` (default the clip's last frame), rig space.
/// Cached until the next key edit.
///
/// # Errors
///
/// `no_rig`, `unknown_clip`, `bad_setting` (no clip), `unknown_joint`, `bad_range`.
pub fn trail(
    world: &mut World,
    joints: &[String],
    clip: Option<&str>,
    from: Option<u32>,
    to: Option<u32>,
) -> Result<EditorTrail, AnimToolError> {
    let (rig_name, _, skeleton, found) = rig_clip(world, clip)?;
    let mut indices = Vec::with_capacity(joints.len());
    for name in joints {
        indices.push(
            skeleton
                .joint_index(name)
                .ok_or_else(|| err("unknown_joint", format!("the preview rig has no joint {name:?}")))?,
        );
    }
    let fps = clip_fps(&found);
    let (from, to) = resolve_trail_range(&found, fps, from, to)?;
    let revision = world.get_resource::<AnimEditor>().map_or(0, |e| e.revision);
    let key = TrailKey {
        revision,
        clip: format!("{rig_name}/{}", found.name),
        joints: indices,
        from,
        to,
        fps_bits: fps.to_bits(),
        base_bits: None,
    };
    let mut tools = world.get_resource_or_insert_with(AnimViewportTools::default);
    let trails = tools.cache.get_or_compute(key, &skeleton, &found, None)?;
    Ok(EditorTrail {
        clip: found.name.clone(),
        fps,
        from,
        to,
        trails,
    })
}

fn rig_name(world: &World) -> String {
    world
        .get_resource::<AnimEditor>()
        .and_then(|e| e.rig.as_ref())
        .map_or_else(|| "Demo biped".to_string(), |r| r.name.clone())
}

fn rig_skeleton(world: &World) -> Arc<Skeleton> {
    world
        .get_resource::<AnimEditor>()
        .and_then(|e| e.rig.as_ref())
        .map_or_else(super::demo_rig::skeleton, |r| Arc::clone(&r.skeleton))
}

/// Creates selection set `name` on the preview rig (the demo biped when none is loaded). Every
/// control must resolve ([`control_joints`]).
///
/// # Errors
///
/// `unknown_control`, and the library's `bad_set_name`, `duplicate_set`, `empty_set`.
pub fn create_set(
    world: &mut World,
    name: &str,
    color: Option<[u8; 3]>,
    controls: &[String],
) -> Result<(), AnimToolError> {
    let skeleton = rig_skeleton(world);
    for c in controls {
        control_joints(world, &skeleton, c)?;
    }
    let rig = rig_name(world);
    let mut tools = world.get_resource_or_insert_with(AnimViewportTools::default);
    tools.sets.entry(rig).or_default().create(name, color, controls)?;
    tools.toast = format!("selection set {name:?} created");
    Ok(())
}

/// Deletes selection set `name` of the preview rig.
///
/// # Errors
///
/// `unknown_set`.
pub fn delete_set(world: &mut World, name: &str) -> Result<(), AnimToolError> {
    let rig = rig_name(world);
    let mut tools = world.get_resource_or_insert_with(AnimViewportTools::default);
    tools.sets.entry(rig).or_default().delete(name)?;
    tools.toast = format!("selection set {name:?} deleted");
    Ok(())
}

/// Selects set `name`: the tool selection becomes exactly its controls, and the Rig Graph
/// panel selects the first of them that is one of its controls. Returns the selection.
///
/// # Errors
///
/// `unknown_set`.
pub fn select_set(world: &mut World, name: &str) -> Result<Vec<String>, AnimToolError> {
    let rig = rig_name(world);
    let controls = {
        let mut tools = world.get_resource_or_insert_with(AnimViewportTools::default);
        let controls = tools.sets.entry(rig).or_default().select(name)?.to_vec();
        tools.selection.clone_from(&controls);
        tools.toast = format!("selected {name:?}");
        controls
    };
    if let Some(mut rig_graph) = world.get_resource_mut::<crate::rig_graph_panel::RigGraphEditor>() {
        let first = controls.iter().find_map(|c| rig_graph.control_index(c));
        if first.is_some() {
            rig_graph.selected = first;
        }
    }
    Ok(controls)
}

/// The preview rig's selection sets, in creation order.
#[must_use]
pub fn list_sets(world: &World) -> Vec<regia_animation::anim_tools::SelectionSet> {
    let rig = rig_name(world);
    world
        .get_resource::<AnimViewportTools>()
        .and_then(|t| t.sets.get(&rig))
        .map(|s| s.list().to_vec())
        .unwrap_or_default()
}

// ---- panel ----------------------------------------------------------------------------------

/// The trail the Rig Graph viewport draws: the selected Rig Graph control's last joint over the
/// clip the working pose was seeded from (else the Clip panel's clip), every frame, rig space.
/// Each point is `(position, key)`. Empty when trails are off, nothing is selected, no preview
/// rig is loaded or the clip is unknown.
#[must_use]
pub fn panel_trail(world: &mut World) -> Vec<(regia_core::math::Vec3, bool)> {
    let show = world
        .get_resource::<AnimViewportTools>()
        .is_none_or(|t| t.show_trails);
    if !show {
        if let Some(mut tools) = world.get_resource_mut::<AnimViewportTools>()
            && tools.toast.starts_with("bad_range:")
        {
            tools.toast.clear();
        }
        return Vec::new();
    }
    let (name, clip) = {
        let Some(rig_graph) = world.get_resource::<crate::rig_graph_panel::RigGraphEditor>() else {
            return Vec::new();
        };
        let Some(name) = rig_graph
            .selected
            .and_then(|s| rig_graph.doc.as_ref()?.controls.get(s))
            .map(|c| c.name.clone())
        else {
            return Vec::new();
        };
        let clip = match &rig_graph.source {
            Some(regia_animation::rig_graph::PresetSource::Clip { clip, .. }) => Some(clip.clone()),
            _ => None,
        };
        (name, clip)
    };
    let Ok((_, _, skeleton, _)) = rig_clip(world, clip.as_deref()) else {
        return Vec::new();
    };
    let Some(joint) = control_joints(world, &skeleton, &name)
        .ok()
        .and_then(|j| j.last().copied())
        .and_then(|j| skeleton.joint_names.get(j as usize).cloned())
    else {
        return Vec::new();
    };
    match trail(world, &[joint], clip.as_deref(), None, None) {
        Ok(t) => {
            if let Some(mut tools) = world.get_resource_mut::<AnimViewportTools>()
                && tools.toast.starts_with("bad_range:")
            {
                tools.toast.clear();
            }
            t.trails
                .first()
                .map(|b| b.points.iter().map(|p| (p.position, p.key)).collect())
                .unwrap_or_default()
        }
        Err(e) => {
            world
                .get_resource_or_insert_with(AnimViewportTools::default)
                .toast = e.to_string();
            Vec::new()
        }
    }
}

/// What the tools row asked for.
enum ToolAction {
    Tween(f32),
    AddSet(String),
    SelectSet(String),
    DeleteSet(String),
}

/// The name a new set takes from the current selection: the Rig Graph panel's selected control,
/// else the Clip panel's selected joint.
fn current_control(world: &World) -> Option<String> {
    let from_rig = world
        .get_resource::<crate::rig_graph_panel::RigGraphEditor>()
        .and_then(|e| {
            e.selected
                .and_then(|s| e.doc.as_ref()?.controls.get(s))
                .map(|c| c.name.clone())
        });
    from_rig.or_else(|| {
        let editor = world.get_resource::<AnimEditor>()?;
        let joint = editor.ui.selected_joint?;
        editor
            .rig
            .as_ref()?
            .skeleton
            .joint_names
            .get(joint as usize)
            .cloned()
    })
}

/// The Animation tools row (motion trail toggle, tween slider and button, selection sets) above
/// the Rig Graph panel. Its actions run once per egui frame.
pub fn tools_row(ui: &mut egui::Ui, world: &mut World) {
    let sets = list_sets(world);
    let mut action = None;
    {
        let mut tools = world.get_resource_or_insert_with(AnimViewportTools::default);
        let tools = &mut *tools;
        ui.horizontal_wrapped(|ui| {
            ui.strong(tr!("ed-anim-animation-tools", "Animation tools"));
            // Toggles commit once per egui frame: a discarded layout pass replays the click and
            // would otherwise flip `show_trails` back (ADR-11679).
            let mut show_trails = tools.show_trails;
            if ui
                .checkbox(&mut show_trails, tr!("ed-anim-motion-trail", "Motion trail"))
                .changed()
                && crate::canvas_keys::first_in_this_frame(
                    ui,
                    egui::Id::new("anim_viewport_tools_show_trails"),
                )
            {
                tools.show_trails = show_trails;
            }
            ui.add(egui::Slider::new(&mut tools.tween_t, -1.0..=2.0).fixed_decimals(2));
            if ui
                .button(tr!("ed-anim-tween", "Tween"))
                .on_hover_text(tr!(
                    "ed-anim-key-the-selected-controls-at",
                    "Key the selected controls at the playhead between the previous and next keys"
                ))
                .clicked()
            {
                action = Some(ToolAction::Tween(tools.tween_t));
            }
            ui.separator();
            for set in &sets {
                let [r, g, b] = set.color;
                let label = egui::RichText::new(set.name.clone()).color(egui::Color32::from_rgb(r, g, b));
                if ui.add(egui::Button::new(label)).clicked() {
                    action = Some(ToolAction::SelectSet(set.name.clone()));
                }
                if ui
                    .add(crate::controls::floor_button(ui, tr!("ed-anim-delete", "Delete")))
                    .clicked()
                {
                    action = Some(ToolAction::DeleteSet(set.name.clone()));
                }
            }
            ui.add(
                crate::controls::floor_singleline(ui, &mut tools.new_set_name)
                    .hint_text(tr!("ed-anim-set-name", "set name"))
                    .desired_width(90.0),
            );
            if ui.button(tr!("ed-anim-add-set", "Add set")).clicked() {
                action = Some(ToolAction::AddSet(tools.new_set_name.trim().to_string()));
            }
        });
    }
    let Some(action) = action else {
        return;
    };
    if !crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("anim_viewport_tools_row")) {
        return;
    }
    let result = match action {
        ToolAction::Tween(t) => tween(world, t, None, None, None).map(|r| {
            format!(
                "tween {:.0} %: {} joints keyed on {}",
                t * 100.0,
                r.keys.len(),
                r.clip
            )
        }),
        ToolAction::AddSet(name) => match current_control(world) {
            Some(control) => {
                create_set(world, &name, None, &[control]).map(|()| format!("set {name:?} added"))
            }
            None => Err(err("nothing_selected", "select a control or a joint first")),
        },
        ToolAction::SelectSet(name) => {
            select_set(world, &name).map(|c| format!("{} controls selected", c.len()))
        }
        ToolAction::DeleteSet(name) => delete_set(world, &name).map(|()| format!("set {name:?} deleted")),
    };
    world
        .get_resource_or_insert_with(AnimViewportTools::default)
        .toast = match result {
        Ok(message) => message,
        // The sentence; the code belongs to the agent error (ADR-8586).
        Err(e) => e.message,
    };
}

// ---- agent methods --------------------------------------------------------------------------

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

const PAGE: &str = "see book/agents/anim-viewport-tools.md";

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

/// The animation tool methods with their handlers.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.anim_trail",
                "editor_anim_trail",
                "Motion trail of preview-rig joints over a frame range of a clip (ADR-11447): per frame the exact \
                 rig-space joint position (the clip sampled over the bind pose, then forward kinematics), the time \
                 and whether the joint has a key there. Cached until the next key edit.",
                &const {
                    [
                        p("bones", "array", true, "Joint names of the preview rig, 1 to 64."),
                        p(
                            "clip",
                            "string",
                            false,
                            "Clip name (default: the Clip panel's clip).",
                        ),
                        p("from", "integer", false, "First frame (default 0)."),
                        p(
                            "to",
                            "integer",
                            false,
                            "Last frame, inclusive (default the clip's last frame; refuses bad_range if from > to or the range exceeds 10000 frames).",
                        ),
                    ]
                },
                "{ clip, fps, from, to, computes, bones: [{ name, joint, points: [{ frame, time, position, key }] }] }",
                false,
            ),
            anim_trail as Handler,
        ),
        (
            m(
                "editor.anim_tween",
                "anim_tween",
                "Tween (breakdown): on each selected control's joints, write a key at the current time blending \
                 the previous and next keys of every channel that has both (translation and scale linear, \
                 rotation slerp). One undo entry.",
                &const {
                    [
                        p(
                            "t",
                            "number",
                            true,
                            "0 = the previous key, 1 = the next key; -1..=2 (outside 0..=1 overshoots).",
                        ),
                        p(
                            "controls",
                            "array",
                            false,
                            "Control names (Rig Graph controls or preview-rig joints); default the tool selection, else the selected control or joint.",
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
                "{ clip, time, t, keys: [{ joint, name, translation, rotation, scale }], skipped: [joint name], revision }",
                true,
            ),
            anim_tween as Handler,
        ),
        (
            m(
                "editor.anim_selection_set",
                "anim_selection_set",
                "Named, colored selection sets of controls on the preview rig: create, delete, select (the tool \
                 selection becomes exactly the set's controls) or list.",
                &const {
                    [
                        p(
                            "action",
                            "string",
                            true,
                            "\"create\", \"delete\", \"select\" or \"list\".",
                        ),
                        p(
                            "name",
                            "string",
                            false,
                            "The set's name (create, delete, select).",
                        ),
                        p(
                            "controls",
                            "array",
                            false,
                            "Control names (create): Rig Graph controls or preview-rig joints.",
                        ),
                        p(
                            "color",
                            "array",
                            false,
                            "[r, g, b] 0..=255 (create; default the next palette color).",
                        ),
                    ]
                },
                "{ sets: [{ name, color, controls }], selection }",
                true,
            ),
            anim_selection_set as Handler,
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

fn tool_error(e: AnimToolError) -> RpcError {
    refused(e.code, e.message)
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

fn frame_param(params: &Value, name: &str) -> Result<Option<u32>, RpcError> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|f| u32::try_from(f).ok())
            .map(Some)
            .ok_or_else(|| refused("bad_range", format!("`{name}` must be a frame number >= 0"))),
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

fn trail_json(skeleton_names: &[String], trails: &[BoneTrail]) -> Vec<Value> {
    trails
        .iter()
        .zip(skeleton_names)
        .map(|(trail, name)| {
            json!({
                "name": name,
                "joint": trail.joint,
                "points": trail.points.iter().map(|p| json!({
                    "frame": p.frame,
                    "time": p.time,
                    "position": [p.position.x, p.position.y, p.position.z],
                    "key": p.key,
                })).collect::<Vec<_>>(),
            })
        })
        .collect()
}

fn anim_trail(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let _span = tracing::info_span!(target: "regia_editor", "anim_trail").entered();
    let bones = names_param(params, "bones")?
        .filter(|b| !b.is_empty() && b.len() <= 64)
        .ok_or_else(|| refused("bad_setting", "`bones` (1 to 64 joint names) is required"))?;
    let clip = params.get("clip").and_then(Value::as_str);
    let from = frame_param(params, "from")?;
    let to = frame_param(params, "to")?;
    let out = trail(world, &bones, clip, from, to).map_err(tool_error)?;
    let computes = world
        .get_resource::<AnimViewportTools>()
        .map_or(0, |t| t.cache.computes());
    Ok(json!({
        "clip": out.clip,
        "fps": out.fps,
        "from": out.from,
        "to": out.to,
        "computes": computes,
        "bones": trail_json(&bones, &out.trails),
    }))
}

fn anim_tween(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let t = number_param(params, "t")?.ok_or_else(|| refused("bad_setting", "`t` (a number) is required"))?;
    let controls = names_param(params, "controls")?;
    let clip = params.get("clip").and_then(Value::as_str).map(str::to_string);
    let time = number_param(params, "time")?;
    let report = tween(world, t, controls, clip.as_deref(), time).map_err(tool_error)?;
    let skeleton = rig_skeleton(world);
    let joint_name = |j: u32| skeleton.joint_names.get(j as usize).cloned().unwrap_or_default();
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
    let revision = world
        .get_resource::<AnimViewportTools>()
        .map_or(0, |t| t.key_revision);
    Ok(json!({
        "clip": report.clip,
        "time": report.time,
        "t": report.t,
        "keys": keys,
        "skipped": report.skipped.iter().map(|j| joint_name(*j)).collect::<Vec<_>>(),
        "revision": revision,
    }))
}

fn sets_json(world: &World) -> Value {
    let sets: Vec<Value> = list_sets(world)
        .iter()
        .map(|s| json!({ "name": s.name, "color": s.color, "controls": s.controls }))
        .collect();
    let selection = world
        .get_resource::<AnimViewportTools>()
        .map(|t| t.selection.clone())
        .unwrap_or_default();
    json!({ "sets": sets, "selection": selection })
}

fn anim_selection_set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = params.get("action").and_then(Value::as_str).ok_or_else(|| {
        refused(
            "bad_setting",
            "`action` (create | delete | select | list) is required",
        )
    })?;
    let name = || {
        params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| refused("bad_set_name", "`name` (string) is required"))
    };
    match action {
        "list" => {}
        "create" => {
            let controls = names_param(params, "controls")?.unwrap_or_default();
            let color = match params.get("color") {
                None | Some(Value::Null) => None,
                Some(Value::Array(c)) if c.len() == 3 => {
                    let mut rgb = [0u8; 3];
                    for (slot, v) in rgb.iter_mut().zip(c) {
                        *slot = v
                            .as_u64()
                            .and_then(|x| u8::try_from(x).ok())
                            .ok_or_else(|| refused("bad_setting", "`color` is [r, g, b] in 0..=255"))?;
                    }
                    Some(rgb)
                }
                Some(_) => return Err(refused("bad_setting", "`color` is [r, g, b] in 0..=255")),
            };
            create_set(world, name()?, color, &controls).map_err(tool_error)?;
        }
        "delete" => delete_set(world, name()?).map_err(tool_error)?,
        "select" => {
            select_set(world, name()?).map_err(tool_error)?;
        }
        other => {
            return Err(refused(
                "bad_setting",
                format!("unknown action {other:?}: create | delete | select | list"),
            ));
        }
    }
    Ok(sets_json(world))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anim::PreviewRig;
    use regia_animation::anim_tools::{motion_trails, tween_rotation};
    use regia_animation::clip::TrackCurve;

    #[test]
    fn animator_mcp_tools_do_not_collide_with_built_ins() {
        let mut seen = std::collections::BTreeSet::new();
        for (method, _) in methods() {
            assert!(
                regia_agent::schema::method_by_tool(method.tool).is_none(),
                "{} is hidden by a built-in MCP tool named {}",
                method.name,
                method.tool
            );
            assert!(seen.insert(method.tool), "repeated MCP tool {}", method.tool);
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

    /// A clip of the demo rig and a joint with an animated rotation track of at least three keys
    /// and a child joint: `(clip, joint, child, [key 0, key 1, key 2] times)`.
    fn keyed_joint(world: &World) -> (String, u32, u32, [f32; 3]) {
        let editor = world.get_resource::<AnimEditor>().expect("editor");
        let rig = editor.rig.as_ref().expect("rig");
        for clip in &rig.clips {
            for track in &clip.tracks {
                let child = (0..rig.skeleton.len())
                    .find(|c| rig.skeleton.parent_of(*c) == Some(track.joint as usize));
                if let (TrackCurve::Animated { times, .. }, Some(child)) = (&track.rotations, child)
                    && times.len() >= 3
                {
                    return (
                        clip.name.clone(),
                        track.joint,
                        child as u32,
                        [times[0], times[1], times[2]],
                    );
                }
            }
        }
        panic!("the demo rig has an animated rotation track on a joint with a child");
    }

    fn joint_name(world: &World, joint: u32) -> String {
        rig_skeleton(world).joint_names[joint as usize].clone()
    }

    #[test]
    fn motion_trail_invalidates_on_key_edit_in_the_editor() {
        let mut world = world_with_demo();
        let (clip, joint, child, [prev, key, next]) = keyed_joint(&world);
        let name = joint_name(&world, joint);
        // The edited joint's rotation moves its child: trail the child.
        let bones = vec![joint_name(&world, child)];
        let before = trail(&mut world, &bones, Some(&clip), None, None).expect("trail");
        let again = trail(&mut world, &bones, Some(&clip), None, None).expect("trail");
        let computes = |w: &World| {
            w.get_resource::<AnimViewportTools>()
                .map_or(0, |t| t.cache.computes())
        };
        assert_eq!(computes(&world), 1, "an unchanged revision reuses the trail");
        assert!(Arc::ptr_eq(&before.trails, &again.trails));

        let undo_len = |w: &World| w.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
        let entries = undo_len(&world);
        // Replace the middle key with a blend of its neighbors.
        let report = tween(&mut world, 0.9, Some(vec![name]), Some(&clip), Some(key)).expect("tween");
        assert!(!report.keys.is_empty());
        assert_eq!(undo_len(&world), entries + 1, "one undo entry");
        let after = trail(&mut world, &bones, Some(&clip), None, None).expect("trail");
        assert_eq!(computes(&world), 2, "the key edit evaluates the trail again");
        let fps = before.fps;
        let mut moved = 0;
        for (a, b) in before.trails[0].points.iter().zip(after.trails[0].points.iter()) {
            if a.position != b.position {
                moved += 1;
                assert!(
                    a.time > prev - 0.5 / fps && a.time < next + 0.5 / fps,
                    "frame {} at {} s moved outside the keys {prev}..{next}",
                    a.frame,
                    a.time
                );
            }
        }
        assert!(moved > 0, "the frame at the replaced key moved");

        assert!(crate::command::undo_world(&mut world));
        let undone = trail(&mut world, &bones, Some(&clip), None, None).expect("trail");
        assert_eq!(computes(&world), 3);
        assert_eq!(*undone.trails, *before.trails, "undo restores the trail exactly");
        // Redo re-applies the same keys: the edited trail again, bit for bit.
        assert!(crate::command::redo_world(&mut world));
        let redone = trail(&mut world, &bones, Some(&clip), None, None).expect("trail");
        assert_eq!(computes(&world), 4);
        assert_eq!(*redone.trails, *after.trails, "redo restores the edited trail");
        assert!(crate::command::undo_world(&mut world));
        // The edited clip equals the original after undo.
        let editor = world.get_resource::<AnimEditor>().expect("editor");
        let restored = editor.rig.as_ref().and_then(|r| r.clip(&clip)).expect("clip");
        let demo = PreviewRig::demo();
        assert_eq!(**restored, **demo.clip(&clip).expect("demo clip"));
    }

    #[test]
    fn tween_defaults_to_selected_joint_without_a_selection_set() {
        let mut world = world_with_demo();
        let (clip, joint, _, [_, key, _]) = keyed_joint(&world);
        world.resource_mut::<AnimEditor>().ui.selected_joint = Some(joint);
        let report = tween(&mut world, 0.5, None, Some(&clip), Some(key))
            .expect("the selected clip joint is the default tween target");
        assert_eq!(report.keys.len(), 1);
        assert_eq!(report.keys[0].joint, joint);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    }

    #[test]
    fn tween_half_is_midpoint_one_undo_entry() {
        let mut world = world_with_demo();
        let (clip, joint, _, [_, key, _]) = keyed_joint(&world);
        let name = joint_name(&world, joint);
        let (q0, q1) = {
            let editor = world.get_resource::<AnimEditor>().expect("editor");
            let c = editor.rig.as_ref().and_then(|r| r.clip(&clip)).expect("clip");
            let track = c.tracks.iter().find(|t| t.joint == joint).expect("track");
            let TrackCurve::Animated { values, .. } = &track.rotations else {
                panic!("animated");
            };
            (values[0], values[2])
        };
        let mid = key;
        let entries = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
        let report = tween(&mut world, 0.5, Some(vec![name.clone()]), Some(&clip), Some(mid)).expect("tween");
        let rotation = report.keys[0].rotation.expect("rotation");
        let reference = q0.slerp(q1, 0.5);
        assert!(
            (rotation - reference)
                .length()
                .min((rotation + reference).length())
                < 1e-6
        );
        let over = tween(&mut world, 1.2, Some(vec![name]), Some(&clip), Some(mid)).expect("overshoot");
        assert_eq!(over.keys[0].rotation, Some(tween_rotation(q0, q1, 1.2)));
        let undo = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
        assert_eq!(undo, entries + 2, "one undo entry per tween call");
    }

    #[test]
    fn selection_set_selects_controls_in_the_editor() {
        let mut world = world_with_demo();
        crate::rig_graph_panel::new_document(&mut world, None);
        let controls: Vec<String> = ["hand_l_ik", "chest_fk", "pelvis"].map(String::from).to_vec();
        create_set(&mut world, "upper", Some([10, 20, 30]), &controls).expect("create");
        let selected = select_set(&mut world, "upper").expect("select");
        assert_eq!(selected, controls);
        let tools = world.get_resource::<AnimViewportTools>().expect("tools");
        assert_eq!(tools.selection, controls, "exactly the set's controls");
        let rig_graph = world
            .get_resource::<crate::rig_graph_panel::RigGraphEditor>()
            .expect("rig graph");
        assert_eq!(rig_graph.selected, rig_graph.control_index("hand_l_ik"));
        let unknown = create_set(&mut world, "bad", None, &["no_such".to_string()]);
        assert_eq!(unknown.err().map(|e| e.code), Some("unknown_control"));
        // An IK effector keys its whole chain, root to tip.
        let skeleton = rig_skeleton(&world);
        let arm = control_joints(&world, &skeleton, "hand_l_ik").expect("joints");
        let names: Vec<&str> = arm
            .iter()
            .map(|j| skeleton.joint_names[*j as usize].as_str())
            .collect();
        assert_eq!(names.first(), Some(&"upperarm_l"));
        assert_eq!(names.last(), Some(&"hand_l"));
    }

    /// The Rig Graph viewport's trail: the selected control's tip joint over the clip the working
    /// pose was seeded from, the same points `editor.anim_trail` returns; none when trails are off.
    #[test]
    fn panel_trail_follows_the_seeded_clip_and_the_selected_control() {
        let mut world = world_with_demo();
        crate::rig_graph_panel::new_document(&mut world, None);
        crate::rig_graph_panel::seed_clip(&mut world, "Walk", 0.2).expect("seed");
        let hand = world
            .get_resource::<crate::rig_graph_panel::RigGraphEditor>()
            .and_then(|e| e.control_index("hand_l_ik"))
            .expect("hand_l_ik");
        world
            .get_resource_mut::<crate::rig_graph_panel::RigGraphEditor>()
            .expect("rig graph")
            .selected = Some(hand);
        let drawn = panel_trail(&mut world);
        let direct = trail(&mut world, &["hand_l".to_string()], Some("Walk"), None, None).expect("trail");
        assert!(drawn.len() > 1);
        let expected: Vec<_> = direct.trails[0]
            .points
            .iter()
            .map(|p| (p.position, p.key))
            .collect();
        assert_eq!(drawn, expected);
        world
            .get_resource_or_insert_with(AnimViewportTools::default)
            .show_trails = false;
        assert!(
            panel_trail(&mut world).is_empty(),
            "the Motion trail box hides it"
        );
    }

    /// `anim_tools_agent_roundtrip` (editor half): the three editor methods answer what the Rust
    /// API computes.
    #[test]
    fn anim_tools_agent_roundtrip() {
        let mut world = world_with_demo();
        let (clip, joint, _, [_, mid, _]) = keyed_joint(&world);
        let name = joint_name(&world, joint);
        let call = |world: &mut World, method: &str, params: Value| -> Result<Value, RpcError> {
            let handler = methods()
                .into_iter()
                .find(|(s, _)| s.name == method)
                .map(|(_, h)| h)
                .expect("registered");
            handler(world, &params)
        };
        // Trail: the same points motion_trails gives.
        let out = call(
            &mut world,
            "editor.anim_trail",
            json!({ "bones": [name], "clip": clip, "from": 0, "to": 20 }),
        )
        .expect("trail");
        let (skeleton, clip_arc) = {
            let editor = world.get_resource::<AnimEditor>().expect("editor");
            let rig = editor.rig.as_ref().expect("rig");
            (
                Arc::clone(&rig.skeleton),
                Arc::clone(rig.clip(&clip).expect("clip")),
            )
        };
        let fps = clip_fps(&clip_arc);
        let direct = motion_trails(&skeleton, &clip_arc, &[joint], 0, 20, fps, None).expect("direct");
        let points = out["bones"][0]["points"].as_array().expect("points");
        assert_eq!(points.len(), 21);
        for (row, p) in points.iter().zip(&direct[0].points) {
            let got: Vec<f32> = row["position"]
                .as_array()
                .expect("position")
                .iter()
                .map(|v| v.as_f64().unwrap_or(f64::NAN) as f32)
                .collect();
            assert_eq!(got, p.position.to_array().to_vec());
            assert_eq!(row["key"], json!(p.key));
        }
        // Tween: the key the library writes on a copy.
        let mut copy = (*clip_arc).clone();
        let expected = tween_joint(&mut copy, joint, mid, 0.25).expect("library tween");
        let out = call(
            &mut world,
            "editor.anim_tween",
            json!({ "t": 0.25, "controls": [name], "clip": clip, "time": mid }),
        )
        .expect("tween");
        let q = expected.rotation.expect("rotation");
        let got: Vec<f32> = out["keys"][0]["rotation"]
            .as_array()
            .expect("rotation")
            .iter()
            .map(|v| v.as_f64().unwrap_or(f64::NAN) as f32)
            .collect();
        assert_eq!(got, vec![q.x, q.y, q.z, q.w]);
        assert_eq!(out["revision"], json!(1));
        // Selection sets: create, list, select, delete.
        let created = call(
            &mut world,
            "editor.anim_selection_set",
            json!({ "action": "create", "name": "arm", "controls": [name], "color": [1, 2, 3] }),
        )
        .expect("create");
        assert_eq!(created["sets"][0]["color"], json!([1, 2, 3]));
        let selected = call(
            &mut world,
            "editor.anim_selection_set",
            json!({ "action": "select", "name": "arm" }),
        )
        .expect("select");
        assert_eq!(selected["selection"], json!([name]));
        assert_eq!(
            list_sets(&world)
                .iter()
                .map(|s| s.name.clone())
                .collect::<Vec<_>>(),
            vec!["arm".to_string()]
        );
        // A tween with no `controls` uses the selection.
        call(
            &mut world,
            "editor.anim_tween",
            json!({ "t": 0.5, "clip": clip, "time": mid }),
        )
        .expect("tween selection");
        call(
            &mut world,
            "editor.anim_selection_set",
            json!({ "action": "delete", "name": "arm" }),
        )
        .expect("delete");
        assert!(list_sets(&world).is_empty());
        // Refusal codes.
        let reason = |r: Result<Value, RpcError>| {
            r.err()
                .and_then(|e| e.data)
                .and_then(|d| d.get("reason").cloned())
                .unwrap_or(Value::Null)
        };
        let cases = [
            (
                "editor.anim_trail",
                json!({ "bones": ["nope"], "clip": clip }),
                "unknown_joint",
            ),
            (
                "editor.anim_trail",
                json!({ "bones": [name], "clip": "nope" }),
                "unknown_clip",
            ),
            (
                "editor.anim_trail",
                json!({ "bones": [name], "clip": clip, "from": 5, "to": 1 }),
                "bad_range",
            ),
            (
                "editor.anim_tween",
                json!({ "t": 3.0, "controls": [name], "clip": clip }),
                "bad_setting",
            ),
            (
                "editor.anim_tween",
                json!({ "t": 0.5, "controls": ["nope"], "clip": clip, "time": mid }),
                "unknown_control",
            ),
            (
                "editor.anim_tween",
                json!({ "t": 0.5, "controls": [name], "clip": clip, "time": 0.0 }),
                "no_neighbor_keys",
            ),
            (
                "editor.anim_selection_set",
                json!({ "action": "select", "name": "gone" }),
                "unknown_set",
            ),
            (
                "editor.anim_selection_set",
                json!({ "action": "create", "name": "x", "controls": [] }),
                "empty_set",
            ),
            (
                "editor.anim_selection_set",
                json!({ "action": "create", "name": "", "controls": [name] }),
                "bad_set_name",
            ),
            (
                "editor.anim_selection_set",
                json!({ "action": "zap" }),
                "bad_setting",
            ),
        ];
        for (method, params, code) in cases {
            assert_eq!(
                reason(call(&mut world, method, params.clone())),
                json!(code),
                "{method} {params}"
            );
        }
        call(
            &mut world,
            "editor.anim_selection_set",
            json!({ "action": "create", "name": "x", "controls": [name] }),
        )
        .expect("create x");
        assert_eq!(
            reason(call(
                &mut world,
                "editor.anim_selection_set",
                json!({ "action": "create", "name": "x", "controls": [name] })
            )),
            json!("duplicate_set")
        );
        let mut bare = World::new();
        assert_eq!(
            reason(call(&mut bare, "editor.anim_trail", json!({ "bones": ["hip"] }))),
            json!("no_rig")
        );
        assert_eq!(
            reason(call(
                &mut world,
                "editor.anim_tween",
                json!({ "t": 0.5, "controls": [], "clip": clip, "time": mid })
            )),
            json!("nothing_selected")
        );
    }

    /// Omitted `to` uses the clip's real last frame (refusing
    /// `bad_range` when the range exceeds 10,000 frames, overflows `u32`, or `from` is past the
    /// clip end), and `panel_trail` surfaces that refusal on the panel toast.
    #[test]
    fn omitted_to_refuses_bad_range_and_panel_trail_sets_toast() {
        let mut world = world_with_demo();
        crate::rig_graph_panel::new_document(&mut world, None);
        {
            let mut editor = world.resource_mut::<AnimEditor>();
            let rig = editor.rig.as_mut().expect("demo rig");
            let mut long = AnimationClip::empty("Long", 400.0);
            long.sample_rate = 30.0;
            rig.clips.push(Arc::new(long));
            let mut huge = AnimationClip::empty("Huge", 1e9);
            huge.sample_rate = 30.0;
            rig.clips.push(Arc::new(huge));
        }

        // Omitted `to` on a 400 s @ 30 fps clip (12,001 frames) refuses `bad_range`.
        assert_eq!(
            trail(&mut world, &["hand_l".to_string()], Some("Long"), None, None)
                .err()
                .map(|e| e.code),
            Some("bad_range")
        );
        // Late `from` with omitted `to` reaches the clip's true last frame 12,000.
        let tail = trail(
            &mut world,
            &["hand_l".to_string()],
            Some("Long"),
            Some(5000),
            None,
        )
        .expect("5000..=12000 fits in MAX_TRAIL_FRAMES");
        assert_eq!(tail.from, 5000);
        assert_eq!(tail.to, 12_000);
        assert_eq!(tail.trails[0].points.len(), 7001);

        // `from` past Walk's last frame (30) with omitted `to` refuses `bad_range`.
        assert_eq!(
            trail(&mut world, &["hand_l".to_string()], Some("Walk"), Some(50), None)
                .err()
                .map(|e| e.code),
            Some("bad_range")
        );
        // Overflowing clip duration with omitted `to` refuses `bad_range`, not frame 0..=0.
        assert_eq!(
            trail(&mut world, &["hand_l".to_string()], Some("Huge"), None, None)
                .err()
                .map(|e| e.code),
            Some("bad_range")
        );

        // `panel_trail` surfaces `bad_range` on `tools.toast` instead of dropping it silently.
        crate::rig_graph_panel::seed_clip(&mut world, "Long", 0.0).expect("seed Long");
        let hand = world
            .resource::<crate::rig_graph_panel::RigGraphEditor>()
            .control_index("hand_l_ik")
            .expect("hand_l_ik");
        world
            .resource_mut::<crate::rig_graph_panel::RigGraphEditor>()
            .selected = Some(hand);
        assert!(panel_trail(&mut world).is_empty());
        let toast = world.resource::<AnimViewportTools>().toast.clone();
        assert!(
            toast.contains("bad_range"),
            "panel_trail must surface bad_range on the toast, got {toast:?}"
        );

        // Switching back to a valid clip clears the stale trail refusal toast.
        crate::rig_graph_panel::seed_clip(&mut world, "Walk", 0.2).expect("seed Walk");
        assert!(panel_trail(&mut world).len() > 1);
        assert!(
            world.resource::<AnimViewportTools>().toast.is_empty(),
            "a valid panel trail clears the stale bad_range toast"
        );
    }

    /// The Motion trail checkbox commits once per egui frame, so a discarded
    /// layout pass replaying the click does not flip `show_trails` back.
    #[test]
    fn motion_trail_checkbox_commits_once_per_frame() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};

        let mut world = world_with_demo();
        let ctx = egui::Context::default();
        let size = [900.0, 200.0];
        let twice = |ui: &mut egui::Ui, world: &mut World| {
            tools_row(ui, world);
            if ui.ctx().current_pass_index() == 0 {
                ui.ctx().request_discard("test: run the pass again");
            }
        };
        frame(&ctx, size, vec![], |ui| twice(ui, &mut world));
        assert!(world.resource::<AnimViewportTools>().show_trails);
        tab_to(&ctx, size, "Motion trail", false, 20, |ui| twice(ui, &mut world));
        frame(
            &ctx,
            size,
            vec![key(egui::Key::Space, egui::Modifiers::NONE)],
            |ui| twice(ui, &mut world),
        );
        frame(&ctx, size, vec![], |ui| twice(ui, &mut world));
        assert!(
            !world.resource::<AnimViewportTools>().show_trails,
            "one press turns Motion trail off and the discarded second pass must not flip it back"
        );
    }
}
