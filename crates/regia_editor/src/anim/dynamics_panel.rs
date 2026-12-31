// SPDX-License-Identifier: MPL-2.0
//! Animation dynamics layer editor UI, viewport gizmo overlay, and `editor.anim_dynamics_*`
//! agent-protocol surface (ADR-14316, `book/agents/anim-dynamics-layer.md`).

use std::collections::BTreeMap;
use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_animation::clip::AnimationClip;
use regia_animation::dynamics_layer::{
    AnimLayer, AnimLayerKind, AnimLayerStack, AxisMotion, BakeOptions, BakeResult, DynamicsBodyKind,
    DynamicsBodyProps, DynamicsBodyRef, DynamicsBodySpec, DynamicsGizmo, DynamicsJointSpec,
    DynamicsLayerError, DynamicsLayerSpec, DynamicsShape, DynamicsSwingType, DynamicsWindSpec, FlattenMode,
    JointAxisLimits, JointDriveConfig, LayerBlendMode, LocalFrame, build_articulation_from_chain,
    clip_canonical_key_bytes, extend_articulation_chain,
};
use regia_animation::skeleton::Skeleton;
use regia_core::math::{Mat4, Quat, Vec3};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use super::viewport_tools::ClipKeyEdit;
use super::{AnimEditor, PreviewRig};
use crate::command::EditorCommand;
#[cfg(test)]
use crate::command::UndoStack;

/// Selection inside the active dynamics layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SelectedDynamicsItem {
    /// Standalone body at index.
    Body(usize),
    /// Articulation at `(articulation_index, link_index)`.
    ArticulationLink(usize, usize),
    /// Wind field at index.
    Wind(usize),
    /// Explicit joint or world attractor at index.
    Joint(usize),
}

/// Session state for the Animation Dynamics Layers tool (per preview rig).
#[derive(Resource)]
pub struct AnimDynamicsEditor {
    /// Animation layer stacks keyed by preview rig display name.
    pub stacks: BTreeMap<String, AnimLayerStack>,
    /// Currently selected layer index in the active rig's stack.
    pub selected_layer: usize,
    /// Currently selected body/link/wind/joint inside the selected dynamics layer.
    pub selected_item: Option<SelectedDynamicsItem>,
    /// Bake / flatten key timing mode.
    pub bake_mode: FlattenMode,
    /// Comma-separated joint chain text box for creating/extending articulations.
    pub chain_input: String,
    /// Last action status message.
    pub toast: String,
    /// The last egui frame that committed an authoring action, preventing repeated passes.
    pub last_action_frame: Option<u64>,
    /// What the last bake or flatten wrote to each clip, by rig display name and clip name.
    baked: BTreeMap<(String, String), BakedClip>,
}

/// A clip written by a bake or flatten. The output already holds every layer up to the baked one,
/// so the next bake of the same clip starts from `base` again and adds no layer twice.
#[derive(Clone)]
struct BakedClip {
    /// The base layer's clip after the bake.
    base: Arc<AnimationClip>,
    /// The clip the bake wrote.
    output: Arc<AnimationClip>,
}

impl Default for AnimDynamicsEditor {
    fn default() -> Self {
        Self {
            stacks: BTreeMap::new(),
            selected_layer: 0,
            selected_item: None,
            bake_mode: FlattenMode::every_frame(),
            chain_input: String::new(),
            toast: String::new(),
            last_action_frame: None,
            baked: BTreeMap::new(),
        }
    }
}

impl AnimDynamicsEditor {
    /// Ensure a stack exists for `rig_name`, seeded with `base_clip` as layer 0 (`"Base"`).
    pub fn ensure_stack(&mut self, rig_name: &str, base_clip: Option<&AnimationClip>) -> &mut AnimLayerStack {
        self.stacks.entry(rig_name.to_string()).or_insert_with(|| {
            let mut stack = AnimLayerStack::new();
            let clip = base_clip
                .cloned()
                .unwrap_or_else(|| AnimationClip::empty("Base", 1.0));
            stack.push(AnimLayer::keyframe("Base", clip));
            stack
        })
    }

    /// Runs a bake or flatten of `rig_name`'s stack that writes over the clip `current`. The
    /// `"Base"` layer is first set to that clip, or, while `current` is still the output of an
    /// earlier bake, to the clip that bake started from. A failed run changes nothing.
    fn bake_over_clip<E>(
        &mut self,
        rig_name: &str,
        clip_name: &str,
        current: &AnimationClip,
        run: impl FnOnce(&mut AnimLayerStack) -> Result<BakeResult, E>,
    ) -> Result<BakeResult, E> {
        let key = (rig_name.to_string(), clip_name.to_string());
        let base = match self.baked.get(&key) {
            Some(baked) if *baked.output == *current => &*baked.base,
            _ => current,
        };
        let mut stack = match self.stacks.get(rig_name) {
            Some(stack) => stack.clone(),
            None => {
                let mut stack = AnimLayerStack::new();
                stack.push(AnimLayer::keyframe("Base", base.clone()));
                stack
            }
        };
        if let Some(layer) = stack.layers.first_mut().filter(|layer| layer.name == "Base")
            && let AnimLayerKind::Keyframe(keys) = &mut layer.kind
            && keys.clip != *base
        {
            keys.clip = base.clone();
            stack.reset_all_worlds();
        }
        let result = run(&mut stack)?;
        if let Some(AnimLayer {
            name,
            kind: AnimLayerKind::Keyframe(keys),
            ..
        }) = stack.layers.first()
            && name == "Base"
        {
            let baked = BakedClip {
                base: Arc::new(keys.clip.clone()),
                output: Arc::new(result.clip.clone()),
            };
            self.baked.insert(key, baked);
        }
        self.stacks.insert(rig_name.to_string(), stack);
        Ok(result)
    }
}

#[derive(Clone)]
struct DynamicsSnapshot {
    stacks: BTreeMap<String, AnimLayerStack>,
    baked: BTreeMap<(String, String), BakedClip>,
    clips: Option<(super::RigSource, Vec<Arc<AnimationClip>>)>,
    selected_layer: usize,
    selected_item: Option<SelectedDynamicsItem>,
}

impl PartialEq for DynamicsSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.stacks == other.stacks && self.clips == other.clips
    }
}

impl DynamicsSnapshot {
    fn capture(world: &World) -> Self {
        Self {
            selected_layer: world
                .get_resource::<AnimDynamicsEditor>()
                .map_or(0, |e| e.selected_layer),
            selected_item: world
                .get_resource::<AnimDynamicsEditor>()
                .and_then(|e| e.selected_item.clone()),
            stacks: world
                .get_resource::<AnimDynamicsEditor>()
                .map(|e| e.stacks.clone())
                .unwrap_or_default(),
            baked: world
                .get_resource::<AnimDynamicsEditor>()
                .map(|e| e.baked.clone())
                .unwrap_or_default(),
            clips: world
                .get_resource::<AnimEditor>()
                .and_then(|e| e.rig.as_ref())
                .map(|r| (r.source.clone(), r.clips.clone())),
        }
    }

    fn restore(&self, world: &mut World) {
        let changed = *self != Self::capture(world);
        let mut dynamics = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
        dynamics.stacks.clone_from(&self.stacks);
        dynamics.baked.clone_from(&self.baked);
        dynamics.selected_layer = self.selected_layer;
        dynamics.selected_item.clone_from(&self.selected_item);
        if let Some((source, clips)) = &self.clips
            && let Some(mut editor) = world.get_resource_mut::<AnimEditor>()
            && let Some(rig) = editor.rig.as_mut().filter(|r| r.source == *source)
            && rig.clips != *clips
        {
            rig.clips.clone_from(clips);
            editor.revision += 1;
        }
        if changed {
            world
                .get_resource_or_insert_with(super::viewport_tools::AnimViewportTools::default)
                .key_revision += 1;
        }
    }
}

struct DynamicsEdit {
    before: DynamicsSnapshot,
    after: DynamicsSnapshot,
}

impl EditorCommand for DynamicsEdit {
    fn apply(&mut self, world: &mut World) {
        self.after.restore(world);
    }
    fn revert(&mut self, world: &mut World) {
        self.before.restore(world);
    }
    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }
    fn changes_level_state(&self) -> bool {
        false
    }
    fn description(&self) -> String {
        "Edit animation dynamics layers".into()
    }
}

fn record_edit(world: &mut World, before: DynamicsSnapshot) {
    let after = DynamicsSnapshot::capture(world);
    if before != after {
        crate::command::apply_and_push(world, DynamicsEdit { before, after });
    }
}

fn validate_authored_stacks(world: &World) -> Result<(), DynamicsLayerError> {
    if let Some(editor) = world.get_resource::<AnimDynamicsEditor>() {
        for stack in editor.stacks.values() {
            for layer in &stack.layers {
                if let Some(dynamics) = layer.as_dynamics() {
                    dynamics.spec.validate()?;
                }
            }
        }
    }
    Ok(())
}

fn edit_transaction(world: &mut World, params: &Value, action: Handler) -> Result<Value, RpcError> {
    let _span = tracing::debug_span!("anim_dynamics_edit").entered();
    let (rig, _, clip) = current_rig_and_clip(world, None)?;
    world
        .get_resource_or_insert_with(AnimDynamicsEditor::default)
        .ensure_stack(&rig.name, Some(&clip));
    let before = DynamicsSnapshot::capture(world);
    let result = action(world, params).and_then(|result| {
        validate_authored_stacks(world).map_err(map_err)?;
        Ok(result)
    });
    match result {
        Ok(result) => {
            record_edit(world, before);
            Ok(result)
        }
        Err(error) => {
            before.restore(world);
            Err(error)
        }
    }
}

/// Draw the Dynamics Layers UI section inside the Animation Clip panel.
#[tracing::instrument(target = "regia_editor", skip_all, name = "anim_dynamics_panel")]
pub fn show(
    ui: &mut egui::Ui,
    world: &mut World,
    rig: &PreviewRig,
    clip_name: &str,
    selected_joint: Option<usize>,
) {
    let base_clip = rig.clip(clip_name).map(|c| (**c).clone());
    let skeleton = Arc::clone(&rig.skeleton);
    let rig_name = rig.name.clone();
    let rig_source = rig.source.clone();

    world
        .get_resource_or_insert_with(AnimDynamicsEditor::default)
        .ensure_stack(&rig_name, base_clip.as_ref());
    let before = DynamicsSnapshot::capture(world);
    let frame = ui.ctx().cumulative_frame_nr();
    let fresh_action = world.resource::<AnimDynamicsEditor>().last_action_frame != Some(frame);
    let mut pending_bake: Option<(usize, bool)> = None;

    egui::CollapsingHeader::new(tr!("ed-anim-dyn-layers", "Dynamics Layers"))
        .default_open(false)
        .show(ui, |ui| {
            let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
            let toast_text = dyn_ed.toast.clone();
            let mut selected_layer = dyn_ed.selected_layer;
            let mut selected_item = dyn_ed.selected_item.clone();
            let mut bake_mode = dyn_ed.bake_mode;
            let mut chain_input = dyn_ed.chain_input.clone();

            {
                let stack = dyn_ed.ensure_stack(&rig_name, base_clip.as_ref());
                if selected_layer >= stack.layers.len() {
                    selected_layer = stack.layers.len().saturating_sub(1);
                }

                // Header buttons: add/remove layer.
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button(tr!("ed-anim-dyn-add-layer", "+ Dynamics Layer"))
                        .clicked()
                    {
                        let name = format!("Dynamics {}", stack.layers.len());
                        selected_layer = stack.push(AnimLayer::dynamics(name, DynamicsLayerSpec::default()));
                        selected_item = None;
                    }
                    if stack.layers.len() > 1
                        && ui
                            .button(tr!("ed-anim-dyn-remove-layer", "- Remove Layer"))
                            .clicked()
                    {
                        stack.layers.remove(selected_layer);
                        selected_layer = selected_layer.min(stack.layers.len().saturating_sub(1));
                        selected_item = None;
                    }
                });

                // Vertical layer stack (top displayed first, bottom base last).
                ui.separator();
                for idx in (0..stack.layers.len()).rev() {
                    let is_sel = idx == selected_layer;
                    let layer = &mut stack.layers[idx];
                    ui.horizontal(|ui| {
                        let mut enabled = layer.enabled;
                        if ui.checkbox(&mut enabled, "").changed() {
                            layer.set_enabled(enabled);
                        }
                        let badge = if layer.is_dynamics() { "[Dyn]" } else { "[Key]" };
                        if ui
                            .selectable_label(is_sel, format!("{badge} {}", layer.name))
                            .clicked()
                        {
                            selected_layer = idx;
                            selected_item = None;
                        }
                        ui.add(
                            egui::DragValue::new(&mut layer.weight)
                                .range(0.0..=1.0)
                                .speed(0.02)
                                .prefix("w "),
                        );
                        egui::ComboBox::from_id_salt(("dyn_blend", idx))
                            .width(86.0)
                            .selected_text(format!("{:?}", layer.blend_mode))
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut layer.blend_mode,
                                    LayerBlendMode::Blend,
                                    tr!("ed-anim-dyn-blend", "Blend"),
                                );
                                ui.selectable_value(
                                    &mut layer.blend_mode,
                                    LayerBlendMode::Additive,
                                    tr!("ed-anim-dyn-additive", "Additive"),
                                );
                                ui.selectable_value(
                                    &mut layer.blend_mode,
                                    LayerBlendMode::Subtractive,
                                    tr!("ed-anim-dyn-subtractive", "Subtractive"),
                                );
                            });
                        if let Some(d) = layer.as_dynamics_mut() {
                            ui.checkbox(
                                &mut d.spec.settings.show_gizmos,
                                tr!("ed-anim-dyn-gizmos", "Gizmos"),
                            );
                        }
                    });
                }

                // Selected dynamics layer tools and properties.
                if let Some(layer) = stack.layers.get_mut(selected_layer)
                    && let Some(dyn_layer) = layer.as_dynamics_mut()
                {
                    let spec = &mut dyn_layer.spec;
                    let mut modified = false;

                    ui.separator();
                    ui.strong(tr!("ed-anim-dyn-layer-settings", "Layer Settings"));
                    ui.horizontal_wrapped(|ui| {
                        modified |= ui
                            .checkbox(
                                &mut spec.settings.gravity_enabled,
                                tr!("ed-anim-dyn-gravity", "Gravity"),
                            )
                            .changed();
                        modified |= ui
                            .add(
                                egui::DragValue::new(&mut spec.settings.gravity[1])
                                    .speed(0.1)
                                    .prefix("gy "),
                            )
                            .changed();
                        modified |= ui
                            .add(
                                egui::DragValue::new(&mut spec.settings.substeps)
                                    .range(1..=32)
                                    .prefix("Substeps "),
                            )
                            .changed();
                        modified |= ui
                            .add(
                                egui::DragValue::new(&mut spec.settings.scale)
                                    .range(0.01..=100.0)
                                    .speed(0.05)
                                    .prefix("Scale "),
                            )
                            .changed();
                        modified |= ui
                            .add(
                                egui::DragValue::new(&mut spec.settings.step_hz)
                                    .range(15.0..=240.0)
                                    .speed(1.0)
                                    .prefix("Hz "),
                            )
                            .changed();
                    });

                    // Add objects (+ menu).
                    ui.separator();
                    let joint_name = selected_joint
                        .and_then(|j| skeleton.joint_names.get(j).cloned())
                        .or_else(|| skeleton.joint_names.first().cloned())
                        .unwrap_or_else(|| "root".to_string());

                    ui.horizontal_wrapped(|ui| {
                        if ui.button(tr!("ed-anim-dyn-add-dynamic", "+ Dynamic")).clicked() {
                            let name = format!("dyn_{}_{}", joint_name, spec.bodies.len());
                            spec.bodies.push(DynamicsBodySpec::dynamic(
                                name,
                                &joint_name,
                                DynamicsShape::Sphere { radius: 0.1 },
                            ));
                            selected_item = Some(SelectedDynamicsItem::Body(spec.bodies.len() - 1));
                            modified = true;
                        }
                        if ui
                            .button(tr!("ed-anim-dyn-add-kinematic", "+ Kinematic"))
                            .clicked()
                        {
                            let name = format!("kin_{}_{}", joint_name, spec.bodies.len());
                            spec.bodies.push(DynamicsBodySpec::kinematic(
                                name,
                                &joint_name,
                                DynamicsShape::Sphere { radius: 0.1 },
                            ));
                            selected_item = Some(SelectedDynamicsItem::Body(spec.bodies.len() - 1));
                            modified = true;
                        }
                        if ui.button(tr!("ed-anim-dyn-add-anchored", "+ Anchored")).clicked() {
                            let name = format!("anc_{}_{}", joint_name, spec.bodies.len());
                            spec.bodies.push(DynamicsBodySpec::anchored(
                                name,
                                &joint_name,
                                DynamicsShape::Box {
                                    half_width: 0.15,
                                    half_height: 0.05,
                                    half_depth: 0.1,
                                },
                            ));
                            selected_item = Some(SelectedDynamicsItem::Body(spec.bodies.len() - 1));
                            modified = true;
                        }
                        if ui.button(tr!("ed-anim-dyn-add-wind", "+ Wind")).clicked() {
                            spec.winds.push(DynamicsWindSpec {
                                name: format!("Wind {}", spec.winds.len()),
                                ..DynamicsWindSpec::default()
                            });
                            selected_item = Some(SelectedDynamicsItem::Wind(spec.winds.len() - 1));
                            modified = true;
                        }
                        if ui
                            .button(tr!("ed-anim-dyn-add-joint", "+ Attractor Joint"))
                            .clicked()
                            && let Some(first_body) = spec.bodies.first()
                        {
                            let jname = format!("Joint {}", spec.joints.len());
                            spec.joints.push(DynamicsJointSpec::world_attractor(
                                jname,
                                DynamicsBodyRef::Body(first_body.name.clone()),
                                LocalFrame::default(),
                                JointDriveConfig::new(20.0, 4.0, 200.0),
                                JointDriveConfig::default(),
                            ));
                            selected_item = Some(SelectedDynamicsItem::Joint(spec.joints.len() - 1));
                            modified = true;
                        }
                    });

                    // Articulation creation row.
                    ui.horizontal(|ui| {
                        ui.label(tr!("ed-anim-dyn-fk-chain", "FK Chain:"));
                        ui.add(
                            crate::controls::floor_singleline(ui, &mut chain_input)
                                .hint_text(tr!("ed-anim-dyn-fk-hint", "joint_a, joint_b, joint_c"))
                                .desired_width(180.0),
                        );
                        if ui
                            .button(tr!("ed-anim-dyn-add-articulation", "+ Articulation"))
                            .clicked()
                        {
                            let joints: Vec<String> = chain_input
                                .split(',')
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                            let chain = if joints.is_empty() {
                                descendant_chain(&skeleton, selected_joint.unwrap_or(0))
                            } else {
                                joints
                            };
                            let extended = if let Some(first) = chain.first()
                                && let Some((ai, existing)) = spec
                                    .articulations
                                    .iter_mut()
                                    .enumerate()
                                    .find(|(_, a)| a.links.last().is_some_and(|l| &l.joint == first))
                            {
                                extend_articulation_chain(&skeleton, existing, &chain).map(|_| ai)
                            } else {
                                let name = format!("Articulation {}", spec.articulations.len());
                                build_articulation_from_chain(
                                    &skeleton,
                                    name,
                                    &chain,
                                    JointDriveConfig::new(4.0, 0.8, 100.0),
                                )
                                .map(|art| {
                                    spec.articulations.push(art);
                                    spec.articulations.len() - 1
                                })
                            };
                            if let Ok(ai) = extended {
                                selected_item = Some(SelectedDynamicsItem::ArticulationLink(ai, 0));
                                modified = true;
                            }
                        }
                    });

                    // Object list + selected item inspector.
                    draw_objects_and_inspector(ui, spec, &mut selected_item, &mut modified);

                    if modified {
                        dyn_layer.reset_world();
                    }

                    // Bake & Flatten controls.
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        egui::ComboBox::from_id_salt("dyn_bake_mode")
                            .selected_text(match bake_mode {
                                FlattenMode::AllFrames { interval: 1, .. } => {
                                    tr!("ed-anim-dyn-all-frames", "All Frames")
                                }
                                FlattenMode::AllFrames { interval: 2, .. } => {
                                    tr!("ed-anim-dyn-on-twos", "On Twos")
                                }
                                FlattenMode::AllFrames { .. } => tr!("ed-anim-dyn-interval", "Interval"),
                                FlattenMode::InDestKeys => tr!("ed-anim-dyn-in-keys", "In Keys"),
                                FlattenMode::UnionKeys => tr!("ed-anim-dyn-union-keys", "Union Keys"),
                            })
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut bake_mode,
                                    FlattenMode::every_frame(),
                                    tr!("ed-anim-dyn-all-frames", "All Frames"),
                                );
                                ui.selectable_value(
                                    &mut bake_mode,
                                    FlattenMode::on_twos(0),
                                    tr!("ed-anim-dyn-on-twos-even", "On Twos (even)"),
                                );
                                ui.selectable_value(
                                    &mut bake_mode,
                                    FlattenMode::on_twos(1),
                                    tr!("ed-anim-dyn-on-twos-odd", "On Twos (odd)"),
                                );
                                ui.selectable_value(
                                    &mut bake_mode,
                                    FlattenMode::InDestKeys,
                                    tr!("ed-anim-dyn-in-keys", "In Keys"),
                                );
                                ui.selectable_value(
                                    &mut bake_mode,
                                    FlattenMode::UnionKeys,
                                    tr!("ed-anim-dyn-union-keys", "Union Keys"),
                                );
                            });
                        if ui.button(tr!("ed-anim-dyn-bake", "Bake Layer")).clicked() {
                            pending_bake = Some((selected_layer, false));
                        }
                        if selected_layer > 0
                            && ui.button(tr!("ed-anim-dyn-flatten", "Flatten Down")).clicked()
                        {
                            pending_bake = Some((selected_layer, true));
                        }
                    });
                }
            }

            dyn_ed.selected_layer = selected_layer;
            dyn_ed.selected_item = selected_item;
            dyn_ed.bake_mode = bake_mode;
            dyn_ed.chain_input = chain_input;

            if !toast_text.is_empty() {
                ui.weak(toast_text);
            }
        });

    if fresh_action && let Some((layer_index, flatten)) = pending_bake {
        world.resource_mut::<AnimDynamicsEditor>().last_action_frame = Some(frame);
        world.insert_resource(PendingDynamicsBake {
            before,
            rig_name,
            rig_source,
            clip_name: clip_name.to_string(),
            skeleton,
            layer_index,
            flatten,
        });
    } else {
        commit_panel_edit(world, frame, before);
    }
}

#[derive(Resource)]
struct PendingDynamicsBake {
    before: DynamicsSnapshot,
    rig_name: String,
    rig_source: super::RigSource,
    clip_name: String,
    skeleton: Arc<Skeleton>,
    layer_index: usize,
    flatten: bool,
}

/// Finish queued clip edits after the Animation editor's resource scope has returned.
pub(crate) fn finish_pending_ui(world: &mut World) {
    let Some(action) = world.remove_resource::<PendingDynamicsBake>() else {
        return;
    };
    let mut before = DynamicsSnapshot::capture(world);
    before.stacks = action.before.stacks;
    before.selected_layer = action.before.selected_layer;
    before.selected_item = action.before.selected_item;
    let result = perform_bake_or_flatten(
        world,
        &action.rig_name,
        &action.rig_source,
        &action.clip_name,
        &action.skeleton,
        action.layer_index,
        action.flatten,
    );
    let toast = match result {
        Ok(message) => {
            record_edit(world, before);
            message
        }
        Err(error) => {
            before.restore(world);
            error.to_string()
        }
    };
    world.resource_mut::<AnimDynamicsEditor>().toast = toast;
}

fn commit_panel_edit(world: &mut World, frame: u64, before: DynamicsSnapshot) {
    if DynamicsSnapshot::capture(world) != before {
        if let Err(error) = validate_authored_stacks(world) {
            before.restore(world);
            world.resource_mut::<AnimDynamicsEditor>().toast = error.to_string();
            return;
        }
        if world.resource::<AnimDynamicsEditor>().last_action_frame != Some(frame) {
            world.resource_mut::<AnimDynamicsEditor>().last_action_frame = Some(frame);
            record_edit(world, before);
        } else {
            before.restore(world);
        }
    }
}

fn draw_objects_and_inspector(
    ui: &mut egui::Ui,
    spec: &mut DynamicsLayerSpec,
    selected: &mut Option<SelectedDynamicsItem>,
    modified: &mut bool,
) {
    ui.horizontal_wrapped(|ui| {
        for (i, b) in spec.bodies.iter().enumerate() {
            let sel = *selected == Some(SelectedDynamicsItem::Body(i));
            if ui
                .selectable_label(sel, format!("{:?}: {}", b.kind, b.name))
                .clicked()
            {
                *selected = Some(SelectedDynamicsItem::Body(i));
            }
        }
        for (ai, a) in spec.articulations.iter().enumerate() {
            for (li, l) in a.links.iter().enumerate() {
                let sel = *selected == Some(SelectedDynamicsItem::ArticulationLink(ai, li));
                if ui
                    .selectable_label(sel, format!("{}[{li}]:{}", a.name, l.joint))
                    .clicked()
                {
                    *selected = Some(SelectedDynamicsItem::ArticulationLink(ai, li));
                }
            }
        }
        for (i, w) in spec.winds.iter().enumerate() {
            let sel = *selected == Some(SelectedDynamicsItem::Wind(i));
            if ui
                .selectable_label(
                    sel,
                    tr!("ed-anim-dyn-wind-item", "Wind: { $name }", name = w.name),
                )
                .clicked()
            {
                *selected = Some(SelectedDynamicsItem::Wind(i));
            }
        }
        for (i, j) in spec.joints.iter().enumerate() {
            let sel = *selected == Some(SelectedDynamicsItem::Joint(i));
            if ui
                .selectable_label(
                    sel,
                    tr!("ed-anim-dyn-joint-item", "Joint: { $name }", name = j.name),
                )
                .clicked()
            {
                *selected = Some(SelectedDynamicsItem::Joint(i));
            }
        }
    });

    match selected.clone() {
        Some(SelectedDynamicsItem::Body(i)) if i < spec.bodies.len() => {
            let body = &mut spec.bodies[i];
            draw_shape_editor(ui, &mut body.shape, &mut body.shape_offset, modified);
            draw_body_props_editor(ui, &mut body.props, modified);
            if body.kind == DynamicsBodyKind::Anchored {
                draw_joint_limits_editor(ui, &mut body.anchor_joint, modified);
            }
        }
        Some(SelectedDynamicsItem::ArticulationLink(ai, li))
            if ai < spec.articulations.len() && li < spec.articulations[ai].links.len() =>
        {
            let art = &mut spec.articulations[ai];
            ui.horizontal(|ui| {
                *modified |= ui
                    .add(
                        egui::DragValue::new(&mut art.angular_drive.stiffness)
                            .range(0.0..=10_000.0)
                            .speed(0.5)
                            .prefix("Drive k "),
                    )
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(&mut art.angular_drive.damping)
                            .range(0.0..=1_000.0)
                            .speed(0.1)
                            .prefix("c "),
                    )
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(&mut art.angular_drive.max_force)
                            .range(0.0..=100_000.0)
                            .speed(5.0)
                            .prefix("max "),
                    )
                    .changed();
            });
            let link = &mut art.links[li];
            draw_shape_editor(ui, &mut link.shape, &mut link.shape_offset, modified);
            draw_body_props_editor(ui, &mut link.props, modified);
            draw_axis_motion_editor(ui, "Twist", &mut link.twist, true, false, modified);
            draw_axis_motion_editor(ui, "Swing1", &mut link.swing1, true, true, modified);
            draw_axis_motion_editor(ui, "Swing2", &mut link.swing2, true, true, modified);
        }
        Some(SelectedDynamicsItem::Wind(i)) if i < spec.winds.len() => {
            let wind = &mut spec.winds[i];
            ui.horizontal_wrapped(|ui| {
                *modified |= ui
                    .checkbox(&mut wind.enabled, tr!("ed-anim-dyn-wind-enabled", "Enabled"))
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(&mut wind.strength)
                            .speed(0.2)
                            .prefix("Strength "),
                    )
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(&mut wind.turbulence_strength)
                            .range(0.0..=1_000.0)
                            .speed(0.1)
                            .prefix("Turb "),
                    )
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(&mut wind.turbulence_frequency)
                            .range(0.0..=100.0)
                            .speed(0.05)
                            .prefix("Freq "),
                    )
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(&mut wind.turbulence_speed)
                            .speed(0.1)
                            .prefix("Speed "),
                    )
                    .changed();
            });
        }
        Some(SelectedDynamicsItem::Joint(i)) if i < spec.joints.len() => {
            let joint = &mut spec.joints[i];
            draw_joint_limits_editor(ui, &mut joint.limits, modified);
        }
        _ => {}
    }
}

fn draw_shape_editor(
    ui: &mut egui::Ui,
    shape: &mut DynamicsShape,
    offset: &mut LocalFrame,
    modified: &mut bool,
) {
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-anim-dyn-shape", "Shape:"));
        let kind_label = match shape {
            DynamicsShape::Sphere { .. } => tr!("ed-anim-dyn-sphere", "Sphere"),
            DynamicsShape::Box { .. } => tr!("ed-anim-dyn-box", "Box"),
            DynamicsShape::Capsule { .. } => tr!("ed-anim-dyn-capsule", "Capsule"),
        };
        egui::ComboBox::from_id_salt("dyn_shape_kind")
            .selected_text(kind_label)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        matches!(shape, DynamicsShape::Sphere { .. }),
                        tr!("ed-anim-dyn-sphere", "Sphere"),
                    )
                    .clicked()
                {
                    *shape = DynamicsShape::Sphere { radius: 0.1 };
                    *modified = true;
                }
                if ui
                    .selectable_label(
                        matches!(shape, DynamicsShape::Box { .. }),
                        tr!("ed-anim-dyn-box", "Box"),
                    )
                    .clicked()
                {
                    *shape = DynamicsShape::Box {
                        half_width: 0.1,
                        half_height: 0.1,
                        half_depth: 0.1,
                    };
                    *modified = true;
                }
                if ui
                    .selectable_label(
                        matches!(shape, DynamicsShape::Capsule { .. }),
                        tr!("ed-anim-dyn-capsule", "Capsule"),
                    )
                    .clicked()
                {
                    *shape = DynamicsShape::Capsule {
                        radius: 0.06,
                        half_height: 0.12,
                    };
                    *modified = true;
                }
            });

        match shape {
            DynamicsShape::Sphere { radius } => {
                *modified |= ui
                    .add(
                        egui::DragValue::new(radius)
                            .range(0.005..=10.0)
                            .speed(0.01)
                            .prefix("r "),
                    )
                    .changed();
            }
            DynamicsShape::Box {
                half_width,
                half_height,
                half_depth,
            } => {
                *modified |= ui
                    .add(
                        egui::DragValue::new(half_width)
                            .range(0.005..=10.0)
                            .speed(0.01)
                            .prefix("hw "),
                    )
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(half_height)
                            .range(0.005..=10.0)
                            .speed(0.01)
                            .prefix("hh "),
                    )
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(half_depth)
                            .range(0.005..=10.0)
                            .speed(0.01)
                            .prefix("hd "),
                    )
                    .changed();
            }
            DynamicsShape::Capsule { radius, half_height } => {
                *modified |= ui
                    .add(
                        egui::DragValue::new(radius)
                            .range(0.005..=10.0)
                            .speed(0.01)
                            .prefix("r "),
                    )
                    .changed();
                *modified |= ui
                    .add(
                        egui::DragValue::new(half_height)
                            .range(0.0..=10.0)
                            .speed(0.01)
                            .prefix("hh "),
                    )
                    .changed();
            }
        }
        *modified |= ui
            .add(
                egui::DragValue::new(&mut offset.position[0])
                    .speed(0.01)
                    .prefix("ox "),
            )
            .changed();
        *modified |= ui
            .add(
                egui::DragValue::new(&mut offset.position[1])
                    .speed(0.01)
                    .prefix("oy "),
            )
            .changed();
        *modified |= ui
            .add(
                egui::DragValue::new(&mut offset.position[2])
                    .speed(0.01)
                    .prefix("oz "),
            )
            .changed();
    });
}

fn draw_body_props_editor(ui: &mut egui::Ui, props: &mut DynamicsBodyProps, modified: &mut bool) {
    ui.horizontal_wrapped(|ui| {
        *modified |= ui
            .add(
                egui::DragValue::new(&mut props.density)
                    .range(0.1..=20_000.0)
                    .speed(1.0)
                    .prefix("Density "),
            )
            .changed();
        *modified |= ui
            .add(
                egui::DragValue::new(&mut props.linear_damping)
                    .range(0.0..=100.0)
                    .speed(0.05)
                    .prefix("LinDamp "),
            )
            .changed();
        *modified |= ui
            .add(
                egui::DragValue::new(&mut props.angular_damping)
                    .range(0.0..=100.0)
                    .speed(0.05)
                    .prefix("AngDamp "),
            )
            .changed();
        *modified |= ui
            .add(
                egui::DragValue::new(&mut props.restitution)
                    .range(0.0..=1.0)
                    .speed(0.02)
                    .prefix("Bounce "),
            )
            .changed();
        *modified |= ui
            .checkbox(
                &mut props.enable_collisions,
                tr!("ed-anim-dyn-collisions", "Collisions"),
            )
            .changed();
        *modified |= ui
            .checkbox(
                &mut props.disable_gravity,
                tr!("ed-anim-dyn-no-gravity", "No Gravity"),
            )
            .changed();
    });
}

fn draw_joint_limits_editor(ui: &mut egui::Ui, limits: &mut JointAxisLimits, modified: &mut bool) {
    draw_axis_motion_editor(ui, "Trans X", &mut limits.translate_x, false, false, modified);
    draw_axis_motion_editor(ui, "Trans Y", &mut limits.translate_y, false, false, modified);
    draw_axis_motion_editor(ui, "Trans Z", &mut limits.translate_z, false, false, modified);
    draw_axis_motion_editor(ui, "Twist", &mut limits.twist, true, false, modified);
    ui.horizontal(|ui| {
        if ui
            .selectable_value(
                &mut limits.swing_type,
                DynamicsSwingType::Cone,
                tr!("ed-anim-dyn-cone", "Cone"),
            )
            .changed()
        {
            // A cone has one angle each way per axis: the wider side of the old range.
            for swing in [&mut limits.swing1, &mut limits.swing2] {
                if let AxisMotion::Limited { low, high } = swing {
                    let reach = low.abs().max(high.abs());
                    (*low, *high) = (-reach, reach);
                }
            }
            *modified = true;
        }
        *modified |= ui
            .selectable_value(
                &mut limits.swing_type,
                DynamicsSwingType::Pyramid,
                tr!("ed-anim-dyn-pyramid", "Pyramid"),
            )
            .changed();
    });
    let symmetric = limits.swing_type == DynamicsSwingType::Cone;
    draw_axis_motion_editor(ui, "Swing1", &mut limits.swing1, true, symmetric, modified);
    draw_axis_motion_editor(ui, "Swing2", &mut limits.swing2, true, symmetric, modified);
    ui.horizontal_wrapped(|ui| {
        *modified |= ui
            .add(
                egui::DragValue::new(&mut limits.linear_drive.stiffness)
                    .range(0.0..=10_000.0)
                    .speed(0.5)
                    .prefix("Lin k "),
            )
            .changed();
        *modified |= ui
            .add(
                egui::DragValue::new(&mut limits.linear_drive.damping)
                    .range(0.0..=1_000.0)
                    .speed(0.1)
                    .prefix("Lin c "),
            )
            .changed();
        *modified |= ui
            .add(
                egui::DragValue::new(&mut limits.angular_drive.stiffness)
                    .range(0.0..=10_000.0)
                    .speed(0.5)
                    .prefix("Ang k "),
            )
            .changed();
        *modified |= ui
            .add(
                egui::DragValue::new(&mut limits.angular_drive.damping)
                    .range(0.0..=1_000.0)
                    .speed(0.1)
                    .prefix("Ang c "),
            )
            .changed();
    });
}

fn draw_axis_motion_editor(
    ui: &mut egui::Ui,
    label: &str,
    motion: &mut AxisMotion,
    rotational: bool,
    symmetric: bool,
    modified: &mut bool,
) {
    ui.horizontal(|ui| {
        ui.label(label);
        let cur = match motion {
            AxisMotion::Locked => tr!("ed-anim-dyn-axis-locked", "Locked"),
            AxisMotion::Limited { .. } => tr!("ed-anim-dyn-axis-limited", "Limited"),
            AxisMotion::Free => tr!("ed-anim-dyn-axis-free", "Free"),
        };
        egui::ComboBox::from_id_salt(("dyn_axis", label))
            .width(80.0)
            .selected_text(cur)
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(
                        matches!(motion, AxisMotion::Locked),
                        tr!("ed-anim-dyn-axis-locked", "Locked"),
                    )
                    .clicked()
                {
                    *motion = AxisMotion::Locked;
                    *modified = true;
                }
                if ui
                    .selectable_label(
                        matches!(motion, AxisMotion::Limited { .. }),
                        tr!("ed-anim-dyn-axis-limited", "Limited"),
                    )
                    .clicked()
                {
                    let lim = if rotational { 0.5 } else { 0.25 };
                    *motion = AxisMotion::Limited { low: -lim, high: lim };
                    *modified = true;
                }
                if ui
                    .selectable_label(
                        matches!(motion, AxisMotion::Free),
                        tr!("ed-anim-dyn-axis-free", "Free"),
                    )
                    .clicked()
                {
                    *motion = AxisMotion::Free;
                    *modified = true;
                }
            });
        if let AxisMotion::Limited { low, high } = motion {
            let max_lim = if rotational { std::f32::consts::PI } else { 100.0 };
            if symmetric {
                let mut half = low.abs().max(high.abs());
                if ui
                    .add(
                        egui::DragValue::new(&mut half)
                            .range(0.0..=max_lim)
                            .speed(0.02)
                            .prefix("Half "),
                    )
                    .changed()
                {
                    *low = -half;
                    *high = half;
                    *modified = true;
                }
                return;
            }
            *modified |= ui
                .add(
                    egui::DragValue::new(low)
                        .range(-max_lim..=*high)
                        .speed(0.02)
                        .prefix("lo "),
                )
                .changed();
            *modified |= ui
                .add(
                    egui::DragValue::new(high)
                        .range(*low..=max_lim)
                        .speed(0.02)
                        .prefix("hi "),
                )
                .changed();
        }
    });
}

fn descendant_chain(skeleton: &Skeleton, start: usize) -> Vec<String> {
    let mut chain = Vec::new();
    let mut cur = start;
    if let Some(name) = skeleton.joint_names.get(cur) {
        chain.push(name.clone());
    }
    while let Some(child) = (0..skeleton.len()).find(|&j| skeleton.parent_of(j) == Some(cur)) {
        chain.push(skeleton.joint_names[child].clone());
        cur = child;
    }
    chain
}

/// Paint and pick the visible dynamics wireframes in the Clip preview viewport.
pub(crate) fn paint_gizmos_projected(
    ui: &mut egui::Ui,
    (rect, projection): (egui::Rect, Mat4),
    world: &mut World,
    rig: &PreviewRig,
    clip: &AnimationClip,
    scrub: f32,
) {
    let _span = tracing::debug_span!("anim_dynamics_gizmos").entered();
    let Some(dyn_ed) = world.get_resource::<AnimDynamicsEditor>() else {
        return;
    };
    let Some(stack) = dyn_ed.stacks.get(&rig.name) else {
        return;
    };
    let mut pose = rig.skeleton.bind_pose_pose();
    regia_animation::dynamics_layer::strict_sample_clip(&rig.skeleton, clip, scrub, &mut pose);
    let painter = ui.painter_at(rect);
    let pointer = ui.input(|i| i.pointer.interact_pos().filter(|p| rect.contains(*p)));
    let mut picked: Option<(f32, usize, SelectedDynamicsItem)> = None;
    for (layer_index, layer) in stack.layers.iter().enumerate() {
        let Some(dynamics) = layer.as_dynamics().filter(|_| layer.enabled) else {
            continue;
        };
        for gizmo in dynamics.gizmos(layer.enabled, &rig.skeleton, &pose) {
            let Some(item) = gizmo_selection(&gizmo, &dynamics.spec) else {
                continue;
            };
            let selected =
                dyn_ed.selected_layer == layer_index && dyn_ed.selected_item.as_ref() == Some(&item);
            let color = if selected {
                egui::Color32::WHITE
            } else {
                match &gizmo {
                    DynamicsGizmo::Shape {
                        kind: DynamicsBodyKind::Dynamic,
                        ..
                    } => egui::Color32::from_rgb(99, 179, 237),
                    DynamicsGizmo::Shape {
                        kind: DynamicsBodyKind::Kinematic,
                        ..
                    } => egui::Color32::from_rgb(245, 176, 65),
                    DynamicsGizmo::Shape {
                        kind: DynamicsBodyKind::Anchored,
                        ..
                    } => egui::Color32::from_rgb(129, 230, 145),
                    DynamicsGizmo::Wind { .. } => egui::Color32::from_rgb(130, 224, 255),
                    DynamicsGizmo::Joint {
                        is_attractor: true, ..
                    } => egui::Color32::from_rgb(255, 120, 180),
                    DynamicsGizmo::Joint { .. } => egui::Color32::from_rgb(255, 220, 90),
                }
            };
            for (a, b) in gizmo_segments(&gizmo) {
                let Some((a, b)) = project_gizmo_segment(projection, rect, a, b) else {
                    continue;
                };
                painter.line_segment([a, b], egui::Stroke::new(if selected { 2.5 } else { 1.5 }, color));
                if let Some(pointer) = pointer {
                    let distance = segment_distance_squared(pointer, a, b);
                    if distance <= 36.0 && picked.as_ref().is_none_or(|(best, _, _)| distance < *best) {
                        picked = Some((distance, layer_index, item.clone()));
                    }
                }
            }
        }
    }
    if ui.input(|i| i.pointer.primary_clicked())
        && let Some((_, layer, item)) = picked
    {
        let mut editor = world.resource_mut::<AnimDynamicsEditor>();
        editor.selected_layer = layer;
        editor.selected_item = Some(item);
    }
}

fn gizmo_selection(gizmo: &DynamicsGizmo, spec: &DynamicsLayerSpec) -> Option<SelectedDynamicsItem> {
    match gizmo {
        DynamicsGizmo::Shape { id, .. } => {
            for (i, body) in spec.bodies.iter().enumerate() {
                if *id == format!("body:{}", body.name) {
                    return Some(SelectedDynamicsItem::Body(i));
                }
            }
            for (i, art) in spec.articulations.iter().enumerate() {
                for j in 0..art.links.len() {
                    if *id == format!("articulation:{}:{j}", art.name) {
                        return Some(SelectedDynamicsItem::ArticulationLink(i, j));
                    }
                }
            }
            None
        }
        DynamicsGizmo::Wind { id, .. } => spec
            .winds
            .iter()
            .position(|w| *id == format!("wind:{}", w.name))
            .map(SelectedDynamicsItem::Wind),
        DynamicsGizmo::Joint { id, .. } => spec
            .joints
            .iter()
            .position(|j| *id == format!("joint:{}", j.name))
            .map(SelectedDynamicsItem::Joint)
            .or_else(|| {
                spec.bodies
                    .iter()
                    .position(|b| *id == format!("anchor:{}", b.name))
                    .map(SelectedDynamicsItem::Body)
            }),
    }
}

#[cfg(test)]
fn project_gizmo_point(projection: Mat4, rect: egui::Rect, point: Vec3) -> Option<egui::Pos2> {
    let clip = projection * point.extend(1.0);
    if !clip.is_finite() || clip.w <= 1e-6 || clip.z < 0.0 || clip.z > clip.w {
        return None;
    }
    Some(super::preview::screen_point(projection, rect, point))
}

fn project_gizmo_segment(
    projection: Mat4,
    rect: egui::Rect,
    a: Vec3,
    b: Vec3,
) -> Option<(egui::Pos2, egui::Pos2)> {
    let mut a = projection * a.extend(1.0);
    let mut b = projection * b.extend(1.0);
    if !a.is_finite() || !b.is_finite() {
        return None;
    }
    // Clip linear homogeneous depth planes before dividing by w, preserving crossing edges.
    for plane in 0..3 {
        let distance = |p: regia_core::math::Vec4| match plane {
            0 => p.z,
            1 => p.w - p.z,
            _ => p.w - 1e-6,
        };
        let da = distance(a);
        let db = distance(b);
        if da < 0.0 && db < 0.0 {
            return None;
        }
        if da < 0.0 || db < 0.0 {
            let intersection = a + (b - a) * (da / (da - db));
            if da < 0.0 {
                a = intersection;
            } else {
                b = intersection;
            }
        }
    }
    let screen = |p: regia_core::math::Vec4| {
        egui::pos2(
            rect.left() + (p.x / p.w * 0.5 + 0.5) * rect.width(),
            rect.top() + (0.5 - p.y / p.w * 0.5) * rect.height(),
        )
    };
    Some((screen(a), screen(b)))
}

fn segment_distance_squared(point: egui::Pos2, a: egui::Pos2, b: egui::Pos2) -> f32 {
    let delta = b - a;
    let length = delta.length_sq();
    let t = if length > 0.0 {
        ((point - a).dot(delta) / length).clamp(0.0, 1.0)
    } else {
        0.0
    };
    point.distance_sq(a + delta * t)
}

fn gizmo_segments(gizmo: &DynamicsGizmo) -> Vec<(Vec3, Vec3)> {
    let mut out = Vec::new();
    match gizmo {
        DynamicsGizmo::Shape {
            shape,
            position,
            rotation,
            ..
        } => {
            let pos = Vec3::from_array(*position);
            let rot = Quat::from_array(*rotation).normalize();
            let mut local = Vec::new();
            let mut arc = |center: Vec3, a: Vec3, b: Vec3, radius: f32, start: f32, end: f32| {
                let point = |t: f32| center + (a * t.cos() + b * t.sin()) * radius;
                for i in 0..16 {
                    local.push((
                        point(start + (end - start) * i as f32 / 16.0),
                        point(start + (end - start) * (i + 1) as f32 / 16.0),
                    ));
                }
            };
            match *shape {
                DynamicsShape::Sphere { radius } => {
                    for (a, b) in [(Vec3::X, Vec3::Y), (Vec3::X, Vec3::Z), (Vec3::Y, Vec3::Z)] {
                        arc(Vec3::ZERO, a, b, radius, 0.0, std::f32::consts::TAU);
                    }
                }
                DynamicsShape::Box {
                    half_width: x,
                    half_height: y,
                    half_depth: z,
                } => {
                    let corners = [
                        Vec3::new(-x, -y, -z),
                        Vec3::new(x, -y, -z),
                        Vec3::new(x, y, -z),
                        Vec3::new(-x, y, -z),
                        Vec3::new(-x, -y, z),
                        Vec3::new(x, -y, z),
                        Vec3::new(x, y, z),
                        Vec3::new(-x, y, z),
                    ];
                    for (a, b) in [
                        (0, 1),
                        (1, 2),
                        (2, 3),
                        (3, 0),
                        (4, 5),
                        (5, 6),
                        (6, 7),
                        (7, 4),
                        (0, 4),
                        (1, 5),
                        (2, 6),
                        (3, 7),
                    ] {
                        local.push((corners[a], corners[b]));
                    }
                }
                DynamicsShape::Capsule { radius, half_height } => {
                    for sign in [-1.0, 1.0] {
                        let center = Vec3::Y * half_height * sign;
                        arc(center, Vec3::X, Vec3::Z, radius, 0.0, std::f32::consts::TAU);
                        for a in [Vec3::X, Vec3::Z] {
                            arc(center, a, Vec3::Y * sign, radius, 0.0, std::f32::consts::PI);
                        }
                    }
                    for direction in [Vec3::X, Vec3::NEG_X, Vec3::Z, Vec3::NEG_Z] {
                        local.push((
                            direction * radius - Vec3::Y * half_height,
                            direction * radius + Vec3::Y * half_height,
                        ));
                    }
                }
            }
            out.extend(local.into_iter().map(|(a, b)| (pos + rot * a, pos + rot * b)));
        }
        DynamicsGizmo::Wind {
            origin, direction, ..
        } => {
            let origin = Vec3::from_array(*origin);
            let direction = Vec3::from_array(*direction).normalize_or_zero();
            let tip = origin + direction * 0.5;
            out.push((origin, tip));
            let side = if direction.cross(Vec3::Y).length_squared() > 1e-6 {
                direction.cross(Vec3::Y).normalize()
            } else {
                Vec3::X
            };
            for sign in [-1.0, 1.0] {
                out.push((tip, tip - direction * 0.1 + side * 0.05 * sign));
            }
        }
        DynamicsGizmo::Joint {
            position_a,
            position_b,
            ..
        } => {
            let a = Vec3::from_array(*position_a);
            let b = Vec3::from_array(*position_b);
            out.push((a, b));
            for center in [a, b] {
                for axis in [Vec3::X, Vec3::Y, Vec3::Z] {
                    out.push((center - axis * 0.025, center + axis * 0.025));
                }
            }
        }
    }
    out
}

fn perform_bake_or_flatten(
    world: &mut World,
    rig_name: &str,
    rig_source: &super::RigSource,
    clip_name: &str,
    skeleton: &Skeleton,
    layer_index: usize,
    flatten: bool,
) -> Result<String, DynamicsLayerError> {
    let (before_clip, mode) = {
        let editor = world.get_resource::<AnimEditor>();
        let before = editor
            .and_then(|e| e.rig.as_ref())
            .and_then(|r| r.clip(clip_name))
            .cloned()
            .unwrap_or_else(|| Arc::new(AnimationClip::empty(clip_name, 1.0)));
        let dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
        (before, dyn_ed.bake_mode)
    };
    let fps = if before_clip.sample_rate.is_finite() && before_clip.sample_rate > 0.0 {
        before_clip.sample_rate
    } else {
        60.0
    };
    let end_frame = (f64::from(before_clip.duration.max(0.0)) * f64::from(fps)).round() as u32;
    let opts = BakeOptions {
        start_frame: 0,
        end_frame: end_frame.max(1),
        clip_fps: fps,
        mode,
        clip_name: clip_name.to_string(),
    };

    let result = {
        let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
        dyn_ed.bake_over_clip(rig_name, clip_name, &before_clip, |stack| {
            if flatten {
                stack.flatten_layer_down(skeleton, layer_index, &opts)
            } else {
                stack.bake_dynamics_layer_in_place(skeleton, layer_index, &opts)
            }
        })?
    };

    let after = Arc::new(result.clip.clone());
    let label = if flatten {
        format!("Flatten dynamics layer into {clip_name}")
    } else {
        format!("Bake dynamics layer to {clip_name}")
    };
    ClipKeyEdit::new(
        label,
        rig_source.clone(),
        clip_name.to_string(),
        before_clip,
        after,
    )
    .apply_or_unwind(world);

    Ok(format!(
        "{} {} keys ({} steps, hash 0x{:016x})",
        if flatten { "Flattened" } else { "Baked" },
        result.key_frame_count,
        result.simulated_steps,
        result.canonical_key_hash
    ))
}

// ----- Editor agent-protocol methods (`editor.anim_dynamics_*`) -----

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

fn refused(reason: &str, message: impl Into<String>) -> RpcError {
    let mut error = RpcError::invalid_params(message);
    if let Some(Value::Object(data)) = error.data.as_mut() {
        data.insert("reason".into(), json!(reason));
        data.insert("hint".into(), json!("see book/agents/anim-dynamics-layer.md"));
    }
    error
}

fn map_err(e: DynamicsLayerError) -> RpcError {
    refused(e.code, e.message)
}

/// Every editor animation dynamics method and its handler.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            m(
                "editor.anim_dynamics_list",
                "editor_anim_dynamics_list",
                "Inspect the Animation editor's dynamics layer stack for the current preview rig.",
                &[],
                "{ rig, layers: [{ index, name, kind, enabled, weight, blend_mode, settings?, bodies?, articulations?, winds?, joints? }] }",
                false,
            ),
            agent_list as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_add_layer",
                "editor_anim_dynamics_add_layer",
                "Add a dynamics or keyframe layer to the preview rig's animation layer stack.",
                &const {
                    [
                        p("name", "string", false, "Layer display name."),
                        p("kind", "string", false, "\"dynamics\" (default) or \"keyframe\"."),
                        p(
                            "blend_mode",
                            "string",
                            false,
                            "\"blend\" (default), \"additive\", or \"subtractive\".",
                        ),
                        p("weight", "number", false, "Layer weight in 0..=1 (default 1)."),
                        p("clip", "string", false, "Clip name for keyframe layers."),
                    ]
                },
                "{ index, name, kind, layer_count }",
                true,
            ),
            agent_add_layer as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_remove_layer",
                "editor_anim_dynamics_remove_layer",
                "Remove a layer from the preview rig's animation layer stack.",
                &const {
                    [p(
                        "layer",
                        "string|integer",
                        true,
                        "Layer name or zero-based index.",
                    )]
                },
                "{ removed, layer_count }",
                true,
            ),
            agent_remove_layer as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_set_layer",
                "editor_anim_dynamics_set_layer",
                "Configure a layer's enable/weight/blend mode and dynamics solver settings (gravity, substeps, scale, step_hz, show_gizmos, seed).",
                &const {
                    [
                        p("layer", "string|integer", true, "Layer name or zero-based index."),
                        p(
                            "enabled",
                            "boolean",
                            false,
                            "Enable or disable layer (disabling drops its world).",
                        ),
                        p("weight", "number", false, "Weight in 0..=1."),
                        p(
                            "blend_mode",
                            "string",
                            false,
                            "\"blend\", \"additive\", or \"subtractive\".",
                        ),
                        p(
                            "gravity_enabled",
                            "boolean",
                            false,
                            "Enable gravity on this dynamics layer.",
                        ),
                        p(
                            "gravity",
                            "array",
                            false,
                            "Gravity acceleration [x, y, z] in m/s^2.",
                        ),
                        p("substeps", "integer", false, "Solver substeps per step (1..=32)."),
                        p("scale", "number", false, "Global linear world scale (> 0)."),
                        p("step_hz", "number", false, "Fixed step rate in Hz (default 60)."),
                        p("show_gizmos", "boolean", false, "Show or hide viewport gizmos."),
                        p("seed", "integer", false, "Deterministic turbulence RNG seed."),
                    ]
                },
                "{ layer }",
                true,
            ),
            agent_set_layer as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_add_body",
                "editor_anim_dynamics_add_body",
                "Add a dynamic, kinematic, or anchored rigid body to a dynamics layer.",
                &const {
                    [
                        p(
                            "layer",
                            "string|integer",
                            true,
                            "Target dynamics layer name or index.",
                        ),
                        p("name", "string", true, "Unique body name in the layer."),
                        p("joint", "string", true, "Skeleton joint name."),
                        p(
                            "kind",
                            "string",
                            false,
                            "\"dynamic\" (default), \"kinematic\", or \"anchored\".",
                        ),
                        p(
                            "shape",
                            "object",
                            false,
                            "Collision shape { kind: \"sphere\"|\"box\"|\"capsule\", radius?, half_width?, half_height?, half_depth? }.",
                        ),
                        p(
                            "props",
                            "object",
                            false,
                            "Rigid body properties { density?, linear_damping?, angular_damping?, max_linear_velocity?, max_angular_velocity?, restitution?, friction?, enable_collisions?, disable_gravity? }.",
                        ),
                        p(
                            "anchor_joint",
                            "object",
                            false,
                            "Optional D6 limits/drives for anchored bodies (all axes start locked); swing_type cone|pyramid and drive_target_position/rotation.",
                        ),
                    ]
                },
                "{ layer, body_index, name, kind }",
                true,
            ),
            agent_add_body as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_add_articulation",
                "editor_anim_dynamics_add_articulation",
                "Create or extend an FK-chain articulation in a dynamics layer, auto-guessing capsule link shapes from the skeleton bind pose.",
                &const {
                    [
                        p(
                            "layer",
                            "string|integer",
                            true,
                            "Target dynamics layer name or index.",
                        ),
                        p("name", "string", true, "Articulation name."),
                        p(
                            "joints",
                            "array",
                            true,
                            "Ordered FK joint names from root to tip.",
                        ),
                        p(
                            "stiffness",
                            "number",
                            false,
                            "Angular drive stiffness (default 4.0).",
                        ),
                        p("damping", "number", false, "Angular drive damping (default 0.8)."),
                        p(
                            "max_force",
                            "number",
                            false,
                            "Angular drive max torque (default 100.0).",
                        ),
                        p(
                            "pin_root",
                            "boolean",
                            false,
                            "Pin root link to animated parent (default true).",
                        ),
                    ]
                },
                "{ layer, articulation_index, name, link_count, extended, links }",
                true,
            ),
            agent_add_articulation as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_add_wind",
                "editor_anim_dynamics_add_wind",
                "Add a directional wind field with deterministic turbulence to a dynamics layer.",
                &const {
                    [
                        p(
                            "layer",
                            "string|integer",
                            true,
                            "Target dynamics layer name or index.",
                        ),
                        p("name", "string", false, "Wind field name."),
                        p(
                            "strength",
                            "number",
                            false,
                            "Base wind force strength (default 5.0).",
                        ),
                        p(
                            "turbulence_strength",
                            "number",
                            false,
                            "Turbulence amplitude (default 1.5).",
                        ),
                        p(
                            "turbulence_frequency",
                            "number",
                            false,
                            "Turbulence frequency (default 0.75).",
                        ),
                        p(
                            "turbulence_speed",
                            "number",
                            false,
                            "Turbulence advection speed (default 2.0).",
                        ),
                        p("position", "array", false, "Gizmo position [x, y, z]."),
                        p(
                            "rotation",
                            "array",
                            false,
                            "Gizmo rotation quaternion [x, y, z, w] (wind blows along local +Z).",
                        ),
                        p("seed", "integer", false, "Deterministic RNG seed."),
                    ]
                },
                "{ layer, wind_index, name }",
                true,
            ),
            agent_add_wind as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_add_joint",
                "editor_anim_dynamics_add_joint",
                "Add a six-DOF joint between two bodies or a single-body world-space attractor to a dynamics layer.",
                &const {
                    [
                        p(
                            "layer",
                            "string|integer",
                            true,
                            "Target dynamics layer name or index.",
                        ),
                        p("name", "string", true, "Joint name."),
                        p(
                            "actor0",
                            "string",
                            false,
                            "First body name (omit or null for a world-space attractor).",
                        ),
                        p("actor1", "string", true, "Second body name."),
                        p(
                            "local_pose0",
                            "array",
                            false,
                            "Anchor 0 position [x, y, z] (world target if actor0 omitted).",
                        ),
                        p(
                            "local_pose1",
                            "array",
                            false,
                            "Anchor 1 position [x, y, z] in actor1 space.",
                        ),
                        p(
                            "limits",
                            "object",
                            false,
                            "Per-axis motion and drives; swing_type cone|pyramid, drive_target_position [x,y,z], drive_target_rotation [x,y,z,w].",
                        ),
                    ]
                },
                "{ layer, joint_index, name, is_attractor }",
                true,
            ),
            agent_add_joint as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_edit_shape",
                "editor_anim_dynamics_edit_shape",
                "Edit the collision shape or local offset of a dynamics body or articulation link.",
                &const {
                    [
                        p(
                            "layer",
                            "string|integer",
                            true,
                            "Target dynamics layer name or index.",
                        ),
                        p("body", "string", false, "Standalone body name."),
                        p(
                            "articulation",
                            "string",
                            false,
                            "Articulation name (requires link_index).",
                        ),
                        p(
                            "link_index",
                            "integer",
                            false,
                            "Zero-based articulation link index.",
                        ),
                        p(
                            "shape",
                            "object",
                            true,
                            "New shape { kind: \"sphere\"|\"box\"|\"capsule\", radius?, half_width?, half_height?, half_depth? }.",
                        ),
                        p(
                            "offset",
                            "array",
                            false,
                            "Optional local position offset [x, y, z].",
                        ),
                    ]
                },
                "{ layer, shape, offset }",
                true,
            ),
            agent_edit_shape as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_gizmos",
                "editor_anim_dynamics_gizmos",
                "Return the viewport gizmos (collision shapes, wind arrows, joint frames) for a dynamics layer at the current playhead.",
                &const {
                    [
                        p(
                            "layer",
                            "string|integer",
                            true,
                            "Target dynamics layer name or index.",
                        ),
                        p(
                            "clip",
                            "string",
                            false,
                            "Clip name (default active Clip panel clip).",
                        ),
                        p(
                            "time",
                            "number",
                            false,
                            "Sample time in seconds (default active playhead).",
                        ),
                    ]
                },
                "{ layer, visible, count, gizmos }",
                false,
            ),
            agent_gizmos as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_bake",
                "editor_anim_dynamics_bake",
                "Deterministically bake a dynamics layer to ordinary keys in Strict mode, updating the preview rig's clip as one undo entry.",
                &const {
                    [
                        p(
                            "layer",
                            "string|integer",
                            true,
                            "Target dynamics layer name or index.",
                        ),
                        p("clip", "string", false, "Destination clip name on preview rig."),
                        p("from", "integer", false, "First frame inclusive (default 0)."),
                        p("to", "integer", false, "Last frame inclusive (default clip end)."),
                        p("fps", "number", false, "Key sample rate in fps."),
                        p(
                            "mode",
                            "string",
                            false,
                            "\"all_frames\" (default), \"on_twos\", \"in_keys\", or \"union_keys\".",
                        ),
                        p(
                            "interval",
                            "integer",
                            false,
                            "Frame interval for all_frames (default 1).",
                        ),
                        p(
                            "offset",
                            "integer",
                            false,
                            "Phase offset for all_frames / on_twos (default 0).",
                        ),
                    ]
                },
                "{ layer, clip, key_frame_count, simulated_steps, canonical_key_bytes, canonical_key_hash }",
                true,
            ),
            agent_bake as Handler,
        ),
        (
            m(
                "editor.anim_dynamics_flatten",
                "editor_anim_dynamics_flatten",
                "Flatten a layer (including a dynamics layer) into the layer directly below it, writing ordinary keys to the preview rig's clip as one undo entry.",
                &const {
                    [
                        p(
                            "layer",
                            "string|integer",
                            true,
                            "Layer name or index (>= 1) to flatten down.",
                        ),
                        p("clip", "string", false, "Destination clip name on preview rig."),
                        p("from", "integer", false, "First frame inclusive (default 0)."),
                        p("to", "integer", false, "Last frame inclusive (default clip end)."),
                        p("fps", "number", false, "Key sample rate in fps."),
                        p(
                            "mode",
                            "string",
                            false,
                            "\"all_frames\", \"on_twos\", \"in_keys\", or \"union_keys\" (default).",
                        ),
                        p("interval", "integer", false, "Frame interval for all_frames."),
                        p(
                            "offset",
                            "integer",
                            false,
                            "Phase offset for all_frames / on_twos.",
                        ),
                    ]
                },
                "{ remaining_layers, clip, key_frame_count, simulated_steps, canonical_key_bytes, canonical_key_hash }",
                true,
            ),
            agent_flatten as Handler,
        ),
    ]
}

fn current_rig_and_clip(
    world: &mut World,
    clip_override: Option<&str>,
) -> Result<(PreviewRig, String, Arc<AnimationClip>), RpcError> {
    let rig = {
        let mut editor = world.get_resource_or_insert_with(AnimEditor::default);
        editor.rig_or_demo().clone()
    };
    let clip_name = match clip_override {
        Some(n) => n.to_string(),
        None => {
            let editor = world.resource::<AnimEditor>();
            editor
                .ui
                .clip
                .clone()
                .or_else(|| rig.clips.first().map(|c| c.name.clone()))
                .ok_or_else(|| refused("unknown_clip", "preview rig has no clips"))?
        }
    };
    let clip = rig
        .clip(&clip_name)
        .cloned()
        .ok_or_else(|| refused("unknown_clip", format!("preview rig has no clip {clip_name:?}")))?;
    Ok((rig, clip_name, clip))
}

fn resolve_stack_layer(stack: &AnimLayerStack, params: &Value) -> Result<usize, RpcError> {
    let Some(val) = params.get("layer") else {
        return Err(refused("unknown_layer", "`layer` is required"));
    };
    if let Some(i) = val.as_u64() {
        let i = i as usize;
        if i < stack.layers.len() {
            return Ok(i);
        }
        return Err(refused(
            "unknown_layer",
            format!("layer index {i} out of range (0..{})", stack.layers.len()),
        ));
    }
    if let Some(name) = val.as_str() {
        return stack
            .find_index(name)
            .ok_or_else(|| refused("unknown_layer", format!("no layer named {name:?}")));
    }
    Err(refused(
        "unknown_layer",
        "`layer` must be an integer index or layer name string",
    ))
}

fn parse_blend_mode(s: &str) -> Result<LayerBlendMode, RpcError> {
    match s {
        "blend" => Ok(LayerBlendMode::Blend),
        "additive" => Ok(LayerBlendMode::Additive),
        "subtractive" => Ok(LayerBlendMode::Subtractive),
        other => Err(refused(
            "bad_setting",
            format!("blend_mode must be blend|additive|subtractive, not {other:?}"),
        )),
    }
}

fn parse_shape(v: &Value) -> Result<DynamicsShape, RpcError> {
    let kind = v
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("bad_setting", "shape.kind is required"))?;
    let shape = match kind {
        "sphere" => DynamicsShape::Sphere {
            radius: v.get("radius").and_then(Value::as_f64).unwrap_or(0.1) as f32,
        },
        "box" => DynamicsShape::Box {
            half_width: v.get("half_width").and_then(Value::as_f64).unwrap_or(0.1) as f32,
            half_height: v.get("half_height").and_then(Value::as_f64).unwrap_or(0.1) as f32,
            half_depth: v.get("half_depth").and_then(Value::as_f64).unwrap_or(0.1) as f32,
        },
        "capsule" => DynamicsShape::Capsule {
            radius: v.get("radius").and_then(Value::as_f64).unwrap_or(0.06) as f32,
            half_height: v.get("half_height").and_then(Value::as_f64).unwrap_or(0.12) as f32,
        },
        other => {
            return Err(refused(
                "bad_setting",
                format!("shape.kind must be sphere|box|capsule, not {other:?}"),
            ));
        }
    };
    shape.validate().map_err(map_err)?;
    Ok(shape)
}

fn parse_vec3_array(v: &Value, name: &str) -> Result<[f32; 3], RpcError> {
    let Some(arr) = v.as_array().filter(|a| a.len() == 3) else {
        return Err(refused("bad_setting", format!("`{name}` must be [x, y, z]")));
    };
    let mut out = [0.0_f32; 3];
    for (i, item) in arr.iter().enumerate() {
        let Some(f) = item.as_f64().map(|x| x as f32).filter(|x| x.is_finite()) else {
            return Err(refused("bad_setting", format!("`{name}[{i}]` must be finite")));
        };
        out[i] = f;
    }
    Ok(out)
}

fn parse_quat_array(v: &Value, name: &str) -> Result<[f32; 4], RpcError> {
    let Some(arr) = v.as_array().filter(|a| a.len() == 4) else {
        return Err(refused("bad_setting", format!("`{name}` must be [x, y, z, w]")));
    };
    let mut out = [0.0_f32; 4];
    for (i, item) in arr.iter().enumerate() {
        let Some(f) = item.as_f64().map(|x| x as f32).filter(|x| x.is_finite()) else {
            return Err(refused("bad_setting", format!("`{name}[{i}]` must be finite")));
        };
        out[i] = f;
    }
    Ok(out)
}

fn parse_axis_motion(v: &Value) -> Result<AxisMotion, RpcError> {
    if let Some(s) = v.as_str() {
        return match s {
            "locked" => Ok(AxisMotion::Locked),
            "free" => Ok(AxisMotion::Free),
            other => Err(refused(
                "bad_setting",
                format!("axis motion string must be locked|free, not {other:?}"),
            )),
        };
    }
    if let Some(obj) = v.as_object() {
        let low = obj.get("low").and_then(Value::as_f64).unwrap_or(-0.5) as f32;
        let high = obj.get("high").and_then(Value::as_f64).unwrap_or(0.5) as f32;
        return Ok(AxisMotion::Limited { low, high });
    }
    Err(refused(
        "bad_setting",
        "axis motion must be \"locked\", \"free\", or { low, high }",
    ))
}

fn parse_joint_limits(v: &Value, base: JointAxisLimits) -> Result<JointAxisLimits, RpcError> {
    let mut out = base;
    if let Some(kind) = v.get("swing_type") {
        out.swing_type = match kind.as_str() {
            Some("cone") => DynamicsSwingType::Cone,
            Some("pyramid") => DynamicsSwingType::Pyramid,
            _ => return Err(refused("bad_setting", "swing_type must be cone|pyramid")),
        };
    }
    if let Some(target) = v.get("drive_target_position") {
        out.drive_target_position = parse_vec3_array(target, "drive_target_position")?;
    }
    if let Some(target) = v.get("drive_target_rotation") {
        out.drive_target_rotation = parse_quat_array(target, "drive_target_rotation")?;
    }
    if let Some(a) = v.get("translate_x") {
        out.translate_x = parse_axis_motion(a)?;
    }
    if let Some(a) = v.get("translate_y") {
        out.translate_y = parse_axis_motion(a)?;
    }
    if let Some(a) = v.get("translate_z") {
        out.translate_z = parse_axis_motion(a)?;
    }
    if let Some(a) = v.get("twist") {
        out.twist = parse_axis_motion(a)?;
    }
    if let Some(a) = v.get("swing1") {
        out.swing1 = parse_axis_motion(a)?;
    }
    if let Some(a) = v.get("swing2") {
        out.swing2 = parse_axis_motion(a)?;
    }
    if let Some(d) = v.get("linear_drive") {
        if let Some(k) = d.get("stiffness").and_then(Value::as_f64) {
            out.linear_drive.stiffness = k as f32;
        }
        if let Some(c) = d.get("damping").and_then(Value::as_f64) {
            out.linear_drive.damping = c as f32;
        }
        if let Some(f) = d.get("max_force").and_then(Value::as_f64) {
            out.linear_drive.max_force = f as f32;
        }
    }
    if let Some(d) = v.get("angular_drive") {
        if let Some(k) = d.get("stiffness").and_then(Value::as_f64) {
            out.angular_drive.stiffness = k as f32;
        }
        if let Some(c) = d.get("damping").and_then(Value::as_f64) {
            out.angular_drive.damping = c as f32;
        }
        if let Some(f) = d.get("max_force").and_then(Value::as_f64) {
            out.angular_drive.max_force = f as f32;
        }
    }
    out.validate().map_err(map_err)?;
    Ok(out)
}

fn layer_to_json(index: usize, layer: &AnimLayer) -> Value {
    let blend = match layer.blend_mode {
        LayerBlendMode::Blend => "blend",
        LayerBlendMode::Additive => "additive",
        LayerBlendMode::Subtractive => "subtractive",
    };
    match &layer.kind {
        AnimLayerKind::Keyframe(kf) => json!({
            "index": index,
            "name": layer.name,
            "kind": "keyframe",
            "enabled": layer.enabled,
            "weight": layer.weight,
            "blend_mode": blend,
            "clip": kf.clip.name,
        }),
        AnimLayerKind::Dynamics(d) => json!({
            "index": index,
            "name": layer.name,
            "kind": "dynamics",
            "enabled": layer.enabled,
            "weight": layer.weight,
            "blend_mode": blend,
            "has_world": d.has_world(),
            "settings": {
                "gravity_enabled": d.spec.settings.gravity_enabled,
                "gravity": d.spec.settings.gravity,
                "substeps": d.spec.settings.substeps,
                "scale": d.spec.settings.scale,
                "step_hz": d.spec.settings.step_hz,
                "show_gizmos": d.spec.settings.show_gizmos,
                "seed": d.spec.settings.seed,
            },
            "bodies": d.spec.bodies.iter().map(|b| json!({
                "name": b.name,
                "joint": b.joint,
                "kind": format!("{:?}", b.kind).to_lowercase(),
                "shape": b.shape,
            })).collect::<Vec<_>>(),
            "articulations": d.spec.articulations.iter().map(|a| json!({
                "name": a.name,
                "links": a.links.iter().map(|l| json!({
                    "joint": l.joint,
                    "shape": l.shape,
                })).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "winds": d.spec.winds.iter().map(|w| json!({
                "name": w.name,
                "enabled": w.enabled,
                "strength": w.strength,
                "turbulence_strength": w.turbulence_strength,
            })).collect::<Vec<_>>(),
            "joints": d.spec.joints.iter().map(|j| json!({
                "name": j.name,
                "is_attractor": j.actor0.is_none(),
            })).collect::<Vec<_>>(),
        }),
    }
}

fn agent_list(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let (rig, _, clip) = current_rig_and_clip(world, None)?;
    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&clip));
    let rows: Vec<Value> = stack
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| layer_to_json(i, l))
        .collect();
    Ok(json!({
        "rig": rig.name,
        "layers": rows,
    }))
}

fn agent_add_layer(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_add_layer_inner)
}

fn agent_add_layer_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let clip_param = params.get("clip").and_then(Value::as_str);
    let (rig, _, base_clip) = current_rig_and_clip(world, clip_param)?;
    let kind = params.get("kind").and_then(Value::as_str).unwrap_or("dynamics");
    let blend = match params.get("blend_mode").and_then(Value::as_str) {
        Some(s) => parse_blend_mode(s)?,
        None => LayerBlendMode::Blend,
    };
    let weight = params
        .get("weight")
        .and_then(Value::as_f64)
        .map_or(1.0, |w| (w as f32).clamp(0.0, 1.0));

    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&base_clip));
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| format!("Dynamics {}", stack.layers.len()));

    let mut layer = match kind {
        "dynamics" => AnimLayer::dynamics(name.clone(), DynamicsLayerSpec::default()),
        "keyframe" => AnimLayer::keyframe(name.clone(), (*base_clip).clone()),
        other => {
            return Err(refused(
                "bad_setting",
                format!("layer kind must be dynamics|keyframe, not {other:?}"),
            ));
        }
    };
    layer.blend_mode = blend;
    layer.weight = weight;
    let index = stack.push(layer);
    Ok(json!({
        "index": index,
        "name": name,
        "kind": kind,
        "layer_count": stack.layers.len(),
    }))
}

fn agent_remove_layer(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_remove_layer_inner)
}

fn agent_remove_layer_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (rig, _, base_clip) = current_rig_and_clip(world, None)?;
    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&base_clip));
    let idx = resolve_stack_layer(stack, params)?;
    let removed = stack.layers.remove(idx);
    Ok(json!({
        "removed": removed.name,
        "layer_count": stack.layers.len(),
    }))
}

fn agent_set_layer(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_set_layer_inner)
}

fn agent_set_layer_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (rig, _, base_clip) = current_rig_and_clip(world, None)?;
    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&base_clip));
    let idx = resolve_stack_layer(stack, params)?;
    let layer = &mut stack.layers[idx];

    if let Some(enabled) = params.get("enabled").and_then(Value::as_bool) {
        layer.set_enabled(enabled);
    }
    if let Some(weight) = params.get("weight").and_then(Value::as_f64) {
        let w = weight as f32;
        if !(w.is_finite() && (0.0..=1.0).contains(&w)) {
            return Err(refused("bad_setting", "weight must be in [0, 1]"));
        }
        layer.weight = w;
    }
    if let Some(mode) = params.get("blend_mode").and_then(Value::as_str) {
        layer.blend_mode = parse_blend_mode(mode)?;
    }

    if let Some(d) = layer.as_dynamics_mut() {
        let s = &mut d.spec.settings;
        if let Some(v) = params.get("gravity_enabled").and_then(Value::as_bool) {
            s.gravity_enabled = v;
        }
        if let Some(v) = params.get("gravity") {
            s.gravity = parse_vec3_array(v, "gravity")?;
        }
        if let Some(v) = params.get("substeps").and_then(Value::as_u64) {
            s.substeps =
                u32::try_from(v).map_err(|_| refused("bad_setting", "substeps must be in 1..=32"))?;
        }
        if let Some(v) = params.get("scale").and_then(Value::as_f64) {
            s.scale = v as f32;
        }
        if let Some(v) = params.get("step_hz").and_then(Value::as_f64) {
            s.step_hz = v as f32;
        }
        if let Some(v) = params.get("show_gizmos").and_then(Value::as_bool) {
            s.show_gizmos = v;
        }
        if let Some(v) = params.get("seed").and_then(Value::as_u64) {
            s.seed = v;
        }
        s.validate().map_err(map_err)?;
        d.reset_world();
    }

    Ok(json!({
        "layer": layer_to_json(idx, &stack.layers[idx]),
    }))
}

fn agent_add_body(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_add_body_inner)
}

fn agent_add_body_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (rig, _, base_clip) = current_rig_and_clip(world, None)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("bad_setting", "`name` is required"))?;
    let joint = params
        .get("joint")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("bad_setting", "`joint` is required"))?;
    if rig.skeleton.joint_index(joint).is_none() {
        return Err(refused(
            "unknown_body",
            format!("skeleton has no joint {joint:?}"),
        ));
    }
    let kind_str = params.get("kind").and_then(Value::as_str).unwrap_or("dynamic");
    let shape = match params.get("shape") {
        Some(v) => parse_shape(v)?,
        None => DynamicsShape::Sphere { radius: 0.1 },
    };

    let mut body = match kind_str {
        "dynamic" => DynamicsBodySpec::dynamic(name, joint, shape),
        "kinematic" => DynamicsBodySpec::kinematic(name, joint, shape),
        "anchored" => DynamicsBodySpec::anchored(name, joint, shape),
        other => {
            return Err(refused(
                "bad_setting",
                format!("body kind must be dynamic|kinematic|anchored, not {other:?}"),
            ));
        }
    };

    if let Some(p) = params.get("props") {
        if let Some(v) = p.get("density").and_then(Value::as_f64) {
            body.props.density = v as f32;
        }
        if let Some(v) = p.get("linear_damping").and_then(Value::as_f64) {
            body.props.linear_damping = v as f32;
        }
        if let Some(v) = p.get("angular_damping").and_then(Value::as_f64) {
            body.props.angular_damping = v as f32;
        }
        if let Some(v) = p.get("max_linear_velocity").and_then(Value::as_f64) {
            body.props.max_linear_velocity = v as f32;
        }
        if let Some(v) = p.get("max_angular_velocity").and_then(Value::as_f64) {
            body.props.max_angular_velocity = v as f32;
        }
        if let Some(v) = p.get("restitution").and_then(Value::as_f64) {
            body.props.restitution = v as f32;
        }
        if let Some(v) = p.get("friction").and_then(Value::as_f64) {
            body.props.friction = v as f32;
        }
        if let Some(v) = p.get("enable_collisions").and_then(Value::as_bool) {
            body.props.enable_collisions = v;
        }
        if let Some(v) = p.get("disable_gravity").and_then(Value::as_bool) {
            body.props.disable_gravity = v;
        }
    }
    if let Some(aj) = params.get("anchor_joint") {
        body.anchor_joint = parse_joint_limits(aj, JointAxisLimits::all_locked())?;
    }
    body.validate().map_err(map_err)?;

    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&base_clip));
    let idx = resolve_stack_layer(stack, params)?;
    let layer_name = stack.layers[idx].name.clone();
    let dyn_layer = stack.layers[idx].as_dynamics_mut().ok_or_else(|| {
        refused(
            "not_dynamics_layer",
            format!("layer {layer_name} is not a dynamics layer"),
        )
    })?;
    dyn_layer.spec.bodies.push(body);
    dyn_layer.reset_world();
    let body_index = dyn_layer.spec.bodies.len() - 1;
    Ok(json!({
        "layer": layer_name,
        "body_index": body_index,
        "name": name,
        "kind": kind_str,
    }))
}

fn agent_add_articulation(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_add_articulation_inner)
}

fn agent_add_articulation_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (rig, _, base_clip) = current_rig_and_clip(world, None)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("bad_setting", "`name` is required"))?;
    let joints: Vec<String> = match params.get("joints") {
        Some(Value::Array(items)) if !items.is_empty() => items
            .iter()
            .map(|v| v.as_str().map(str::to_string))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| refused("bad_chain", "`joints` must be an array of joint names"))?,
        _ => {
            return Err(refused(
                "bad_chain",
                "`joints` (non-empty array of FK joint names) is required",
            ));
        }
    };
    let stiffness = params.get("stiffness").and_then(Value::as_f64).unwrap_or(4.0) as f32;
    let damping = params.get("damping").and_then(Value::as_f64).unwrap_or(0.8) as f32;
    let max_force = params.get("max_force").and_then(Value::as_f64).unwrap_or(100.0) as f32;
    let pin_root = params.get("pin_root").and_then(Value::as_bool).unwrap_or(true);

    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&base_clip));
    let idx = resolve_stack_layer(stack, params)?;
    let layer_name = stack.layers[idx].name.clone();
    let dyn_layer = stack.layers[idx].as_dynamics_mut().ok_or_else(|| {
        refused(
            "not_dynamics_layer",
            format!("layer {layer_name} is not a dynamics layer"),
        )
    })?;

    // If selection starts on the trailing link of an existing articulation, extend it.
    let (art_idx, extended) = if let Some((ai, existing)) = dyn_layer
        .spec
        .articulations
        .iter_mut()
        .enumerate()
        .find(|(_, a)| a.links.last().is_some_and(|l| l.joint == joints[0]))
    {
        extend_articulation_chain(&rig.skeleton, existing, &joints).map_err(map_err)?;
        (ai, true)
    } else {
        let mut art = build_articulation_from_chain(
            &rig.skeleton,
            name,
            &joints,
            JointDriveConfig::new(stiffness, damping, max_force),
        )
        .map_err(map_err)?;
        art.pin_root = pin_root;
        dyn_layer.spec.articulations.push(art);
        (dyn_layer.spec.articulations.len() - 1, false)
    };
    dyn_layer.reset_world();

    let art = &dyn_layer.spec.articulations[art_idx];
    Ok(json!({
        "layer": layer_name,
        "articulation_index": art_idx,
        "name": art.name,
        "link_count": art.links.len(),
        "extended": extended,
        "links": art.links.iter().map(|l| json!({
            "joint": l.joint,
            "shape": l.shape,
            "offset": l.shape_offset.position,
        })).collect::<Vec<_>>(),
    }))
}

fn agent_add_wind(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_add_wind_inner)
}

fn agent_add_wind_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (rig, _, base_clip) = current_rig_and_clip(world, None)?;
    let mut wind = DynamicsWindSpec::default();
    if let Some(n) = params.get("name").and_then(Value::as_str) {
        wind.name = n.to_string();
    }
    if let Some(v) = params.get("strength").and_then(Value::as_f64) {
        wind.strength = v as f32;
    }
    if let Some(v) = params.get("turbulence_strength").and_then(Value::as_f64) {
        wind.turbulence_strength = v as f32;
    }
    if let Some(v) = params.get("turbulence_frequency").and_then(Value::as_f64) {
        wind.turbulence_frequency = v as f32;
    }
    if let Some(v) = params.get("turbulence_speed").and_then(Value::as_f64) {
        wind.turbulence_speed = v as f32;
    }
    if let Some(v) = params.get("position") {
        wind.frame.position = parse_vec3_array(v, "position")?;
    }
    if let Some(v) = params.get("rotation") {
        wind.frame.rotation = parse_quat_array(v, "rotation")?;
    }
    if let Some(v) = params.get("seed").and_then(Value::as_u64) {
        wind.seed = v;
    }
    wind.validate().map_err(map_err)?;

    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&base_clip));
    let idx = resolve_stack_layer(stack, params)?;
    let layer_name = stack.layers[idx].name.clone();
    let dyn_layer = stack.layers[idx].as_dynamics_mut().ok_or_else(|| {
        refused(
            "not_dynamics_layer",
            format!("layer {layer_name} is not a dynamics layer"),
        )
    })?;
    let wind_name = wind.name.clone();
    dyn_layer.spec.winds.push(wind);
    dyn_layer.reset_world();
    Ok(json!({
        "layer": layer_name,
        "wind_index": dyn_layer.spec.winds.len() - 1,
        "name": wind_name,
    }))
}

fn agent_add_joint(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_add_joint_inner)
}

fn agent_add_joint_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (rig, _, base_clip) = current_rig_and_clip(world, None)?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("bad_setting", "`name` is required"))?;
    let actor1_name = params
        .get("actor1")
        .and_then(Value::as_str)
        .ok_or_else(|| refused("bad_setting", "`actor1` is required"))?;
    let actor0 = params
        .get("actor0")
        .and_then(Value::as_str)
        .map(|s| DynamicsBodyRef::Body(s.to_string()));
    let is_attractor = actor0.is_none();

    let mut joint = match actor0 {
        Some(a0) => DynamicsJointSpec::between(name, a0, DynamicsBodyRef::Body(actor1_name.into())),
        None => DynamicsJointSpec::world_attractor(
            name,
            DynamicsBodyRef::Body(actor1_name.into()),
            LocalFrame::default(),
            JointDriveConfig::new(20.0, 4.0, 200.0),
            JointDriveConfig::default(),
        ),
    };
    if let Some(p0) = params.get("local_pose0") {
        joint.local_pose0.position = parse_vec3_array(p0, "local_pose0")?;
    }
    if let Some(p1) = params.get("local_pose1") {
        joint.local_pose1.position = parse_vec3_array(p1, "local_pose1")?;
    }
    if let Some(lim) = params.get("limits") {
        joint.limits = parse_joint_limits(lim, joint.limits)?;
    }
    joint.validate().map_err(map_err)?;

    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&base_clip));
    let idx = resolve_stack_layer(stack, params)?;
    let layer_name = stack.layers[idx].name.clone();
    let dyn_layer = stack.layers[idx].as_dynamics_mut().ok_or_else(|| {
        refused(
            "not_dynamics_layer",
            format!("layer {layer_name} is not a dynamics layer"),
        )
    })?;
    dyn_layer.spec.joints.push(joint);
    dyn_layer.reset_world();
    Ok(json!({
        "layer": layer_name,
        "joint_index": dyn_layer.spec.joints.len() - 1,
        "name": name,
        "is_attractor": is_attractor,
    }))
}

fn agent_edit_shape(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_edit_shape_inner)
}

fn agent_edit_shape_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (rig, _, base_clip) = current_rig_and_clip(world, None)?;
    let shape_val = params
        .get("shape")
        .ok_or_else(|| refused("bad_setting", "`shape` object is required"))?;
    let new_shape = parse_shape(shape_val)?;
    let new_offset = match params.get("offset") {
        Some(v) => Some(parse_vec3_array(v, "offset")?),
        None => None,
    };

    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&base_clip));
    let idx = resolve_stack_layer(stack, params)?;
    let layer_name = stack.layers[idx].name.clone();
    let dyn_layer = stack.layers[idx].as_dynamics_mut().ok_or_else(|| {
        refused(
            "not_dynamics_layer",
            format!("layer {layer_name} is not a dynamics layer"),
        )
    })?;

    let final_offset = if let Some(body_name) = params.get("body").and_then(Value::as_str) {
        let b = dyn_layer
            .spec
            .bodies
            .iter_mut()
            .find(|b| b.name == body_name)
            .ok_or_else(|| refused("unknown_body", format!("no body named {body_name:?}")))?;
        b.shape = new_shape;
        if let Some(off) = new_offset {
            b.shape_offset.position = off;
        }
        b.shape_offset.position
    } else if let Some(art_name) = params.get("articulation").and_then(Value::as_str) {
        let li = params
            .get("link_index")
            .and_then(Value::as_u64)
            .ok_or_else(|| refused("bad_setting", "`link_index` is required for articulation"))?
            as usize;
        let art = dyn_layer
            .spec
            .articulations
            .iter_mut()
            .find(|a| a.name == art_name)
            .ok_or_else(|| {
                refused(
                    "unknown_articulation",
                    format!("no articulation named {art_name:?}"),
                )
            })?;
        let link_count = art.links.len();
        let link = art.links.get_mut(li).ok_or_else(|| {
            refused(
                "unknown_articulation",
                format!("link_index {li} out of range (0..{link_count})"),
            )
        })?;
        link.shape = new_shape;
        if let Some(off) = new_offset {
            link.shape_offset.position = off;
        }
        link.shape_offset.position
    } else {
        return Err(refused(
            "bad_setting",
            "provide either `body` or `articulation` + `link_index`",
        ));
    };

    dyn_layer.reset_world();
    Ok(json!({
        "layer": layer_name,
        "shape": new_shape,
        "offset": final_offset,
    }))
}

fn agent_gizmos(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let clip_param = params.get("clip").and_then(Value::as_str);
    let (rig, _, clip) = current_rig_and_clip(world, clip_param)?;
    let time = params
        .get("time")
        .and_then(Value::as_f64)
        .map(|t| t as f32)
        .unwrap_or_else(|| world.resource::<AnimEditor>().ui.scrub);
    let mut pose = rig.skeleton.bind_pose_pose();
    clip.sample_pose(time, &mut pose);

    let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
    let stack = dyn_ed.ensure_stack(&rig.name, Some(&clip));
    let idx = resolve_stack_layer(stack, params)?;
    let layer = &stack.layers[idx];
    let dyn_layer = layer.as_dynamics().ok_or_else(|| {
        refused(
            "not_dynamics_layer",
            format!("layer {} is not a dynamics layer", layer.name),
        )
    })?;
    let gizmos = dyn_layer.gizmos(layer.enabled, &rig.skeleton, &pose);
    Ok(json!({
        "layer": layer.name,
        "visible": layer.enabled && dyn_layer.spec.settings.show_gizmos,
        "count": gizmos.len(),
        "gizmos": gizmos,
    }))
}

fn parse_editor_bake_options(
    params: &Value,
    clip: &AnimationClip,
    default_mode: &str,
) -> Result<BakeOptions, RpcError> {
    let fps = match params.get("fps") {
        None | Some(Value::Null) => {
            if clip.sample_rate.is_finite() && clip.sample_rate > 0.0 {
                clip.sample_rate
            } else {
                60.0
            }
        }
        Some(v) => v
            .as_f64()
            .map(|f| f as f32)
            .filter(|f| f.is_finite() && *f > 0.0 && *f <= 480.0)
            .ok_or_else(|| refused("bad_setting", "`fps` must be in (0, 480]"))?,
    };
    let start_frame = params.get("from").and_then(Value::as_u64).map_or(0, |v| v as u32);
    let end_frame = match params.get("to").and_then(Value::as_u64) {
        Some(v) => v as u32,
        None => ((f64::from(clip.duration.max(0.0)) * f64::from(fps)).round() as u32).max(1),
    };
    let mode_str = params.get("mode").and_then(Value::as_str).unwrap_or(default_mode);
    let mode = match mode_str {
        "all_frames" => FlattenMode::AllFrames {
            interval: params
                .get("interval")
                .and_then(Value::as_u64)
                .map_or(1, |v| v as u32),
            offset: params
                .get("offset")
                .and_then(Value::as_u64)
                .map_or(0, |v| v as u32),
        },
        "on_twos" => FlattenMode::on_twos(
            params
                .get("offset")
                .and_then(Value::as_u64)
                .map_or(0, |v| v as u32),
        ),
        "in_keys" | "in_dest_keys" => FlattenMode::InDestKeys,
        "union_keys" => FlattenMode::UnionKeys,
        other => {
            return Err(refused(
                "bad_setting",
                format!("mode must be all_frames|on_twos|in_keys|union_keys, not {other:?}"),
            ));
        }
    };
    let opts = BakeOptions {
        start_frame,
        end_frame,
        clip_fps: fps,
        mode,
        clip_name: clip.name.clone(),
    };
    opts.validate().map_err(map_err)?;
    Ok(opts)
}

fn push_clip_undo(
    world: &mut World,
    rig: &PreviewRig,
    clip_name: &str,
    before: Arc<AnimationClip>,
    after: Arc<AnimationClip>,
    label: String,
) {
    ClipKeyEdit::new(label, rig.source.clone(), clip_name.to_string(), before, after).apply_or_unwind(world);
}

fn agent_bake(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_bake_inner)
}

fn agent_bake_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let clip_param = params.get("clip").and_then(Value::as_str);
    let (rig, clip_name, before_clip) = current_rig_and_clip(world, clip_param)?;
    let opts = parse_editor_bake_options(params, &before_clip, "all_frames")?;

    let (layer_name, result) = {
        let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
        let stack = dyn_ed.ensure_stack(&rig.name, Some(&before_clip));
        let idx = resolve_stack_layer(stack, params)?;
        let lname = stack.layers[idx].name.clone();
        let res = dyn_ed
            .bake_over_clip(&rig.name, &clip_name, &before_clip, |stack| {
                stack.bake_dynamics_layer_in_place(&rig.skeleton, idx, &opts)
            })
            .map_err(map_err)?;
        (lname, res)
    };
    let bytes = clip_canonical_key_bytes(&result.clip);
    push_clip_undo(
        world,
        &rig,
        &clip_name,
        before_clip,
        Arc::new(result.clip),
        format!("Bake dynamics layer {layer_name}"),
    );

    Ok(json!({
        "layer": layer_name,
        "clip": clip_name,
        "key_frame_count": result.key_frame_count,
        "simulated_steps": result.simulated_steps,
        "canonical_key_bytes": bytes.len(),
        "canonical_key_hash": format!("0x{:016x}", result.canonical_key_hash),
    }))
}

fn agent_flatten(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    edit_transaction(world, params, agent_flatten_inner)
}

fn agent_flatten_inner(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let clip_param = params.get("clip").and_then(Value::as_str);
    let (rig, clip_name, before_clip) = current_rig_and_clip(world, clip_param)?;
    let opts = parse_editor_bake_options(params, &before_clip, "union_keys")?;

    let (remaining, result) = {
        let mut dyn_ed = world.get_resource_or_insert_with(AnimDynamicsEditor::default);
        let stack = dyn_ed.ensure_stack(&rig.name, Some(&before_clip));
        let idx = resolve_stack_layer(stack, params)?;
        let res = dyn_ed
            .bake_over_clip(&rig.name, &clip_name, &before_clip, |stack| {
                stack.flatten_layer_down(&rig.skeleton, idx, &opts)
            })
            .map_err(map_err)?;
        let remaining = dyn_ed.stacks.get(&rig.name).map_or(0, |stack| stack.layers.len());
        (remaining, res)
    };
    let bytes = clip_canonical_key_bytes(&result.clip);
    push_clip_undo(
        world,
        &rig,
        &clip_name,
        before_clip,
        Arc::new(result.clip),
        format!("Flatten layer into {clip_name}"),
    );

    Ok(json!({
        "remaining_layers": remaining,
        "clip": clip_name,
        "key_frame_count": result.key_frame_count,
        "simulated_steps": result.simulated_steps,
        "canonical_key_bytes": bytes.len(),
        "canonical_key_hash": format!("0x{:016x}", result.canonical_key_hash),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn panel_button_click_is_applied_once_in_a_discarded_frame() {
        fn text_center(shape: &egui::Shape, label: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(text) if text.galley.text() == label => {
                    Some(text.pos + text.galley.size() * 0.5)
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| text_center(shape, label)),
                _ => None,
            }
        }
        fn draw(
            ctx: &egui::Context,
            world: &mut World,
            rig: &PreviewRig,
            clip: &str,
            frame: u32,
            events: Vec<egui::Event>,
            discard: bool,
        ) -> egui::FullOutput {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 900.0),
                    )),
                    time: Some(f64::from(frame) / 60.0),
                    events,
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        show(ui, world, rig, clip, None);
                        if discard && ui.ctx().current_pass_index() == 0 {
                            ui.ctx().request_discard("repeat the interactive panel pass");
                        }
                    });
                },
            );
            // No renderer applies the font atlas updates; dropping them unapplied trips epaint's
            // debug assertion.
            output.textures_delta.clear();
            output
        }
        let mut world = World::new();
        world.init_resource::<UndoStack>();
        let (rig, clip, _) = current_rig_and_clip(&mut world, None).expect("rig");
        let ctx = egui::Context::default();
        let first = draw(&ctx, &mut world, &rig, &clip, 0, vec![], false);
        let header = first
            .shapes
            .iter()
            .find_map(|shape| text_center(&shape.shape, "Dynamics Layers"))
            .expect("header");
        let click = |pos, pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        draw(&ctx, &mut world, &rig, &clip, 1, click(header, true), false);
        draw(&ctx, &mut world, &rig, &clip, 2, click(header, false), false);
        let mut layout = draw(&ctx, &mut world, &rig, &clip, 3, vec![], false);
        for frame in 4..24 {
            layout = draw(&ctx, &mut world, &rig, &clip, frame, vec![], false);
        }
        let button = layout
            .shapes
            .iter()
            .find_map(|shape| text_center(&shape.shape, "+ Dynamics Layer"))
            .expect("add button");
        draw(&ctx, &mut world, &rig, &clip, 24, click(button, true), false);
        let output = draw(&ctx, &mut world, &rig, &clip, 25, click(button, false), true);
        assert!(output.platform_output.num_completed_passes >= 2);
        assert_eq!(
            world.resource::<AnimDynamicsEditor>().stacks[&rig.name]
                .layers
                .len(),
            2
        );
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 1);
    }

    #[test]
    fn panel_bake_updates_clip_after_editor_resource_scope() {
        let mut world = World::new();
        agent_add_layer(&mut world, &json!({"name":"secondary"})).expect("layer");
        let (rig, clip_name, before_clip) = current_rig_and_clip(&mut world, None).expect("rig");
        agent_add_body(
            &mut world,
            &json!({"layer":1,"name":"tip","joint":rig.skeleton.joint_names[1]}),
        )
        .expect("body");
        world.resource_scope(|world, _editor: Mut<AnimEditor>| {
            let before = DynamicsSnapshot::capture(world);
            world.insert_resource(PendingDynamicsBake {
                before,
                rig_name: rig.name.clone(),
                rig_source: rig.source.clone(),
                clip_name: clip_name.clone(),
                skeleton: Arc::clone(&rig.skeleton),
                layer_index: 1,
                flatten: false,
            });
        });
        finish_pending_ui(&mut world);
        let (_, _, after_clip) = current_rig_and_clip(&mut world, Some(&clip_name)).expect("after");
        assert_ne!(
            before_clip, after_clip,
            "bake must update the loaded preview clip"
        );
    }

    #[test]
    fn viewport_wireframe_click_selects_its_authoring_item() {
        let mut world = World::new();
        agent_add_layer(&mut world, &json!({"name":"secondary"})).expect("layer");
        agent_add_wind(
            &mut world,
            &json!({"layer":1,"name":"wind","position":[0.0,0.0,0.5]}),
        )
        .expect("wind");
        let (rig, _, clip) = current_rig_and_clip(&mut world, None).expect("rig");
        let ctx = egui::Context::default();
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(200.0, 200.0));
        for pressed in [true, false] {
            let input = egui::RawInput {
                screen_rect: Some(rect),
                events: vec![
                    egui::Event::PointerMoved(rect.center()),
                    egui::Event::PointerButton {
                        pos: rect.center(),
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    paint_gizmos_projected(ui, (rect, Mat4::IDENTITY), &mut world, &rig, &clip, 0.0);
                });
            });
            // No renderer applies the font atlas updates; dropping them unapplied trips epaint's
            // debug assertion.
            output.textures_delta.clear();
        }
        let editor = world.resource::<AnimDynamicsEditor>();
        assert_eq!(editor.selected_layer, 1);
        assert_eq!(editor.selected_item, Some(SelectedDynamicsItem::Wind(0)));
    }

    #[test]
    fn repeated_panel_pass_commits_one_authoring_action() {
        let mut world = World::new();
        agent_list(&mut world, &json!({})).expect("base");
        world.init_resource::<UndoStack>();
        let before = DynamicsSnapshot::capture(&world);
        agent_add_layer_inner(&mut world, &json!({"name":"secondary"})).expect("first pass");
        commit_panel_edit(&mut world, 9, before.clone());
        let after = DynamicsSnapshot::capture(&world);
        agent_add_layer_inner(&mut world, &json!({"name":"duplicate"})).expect("second pass");
        commit_panel_edit(&mut world, 9, after.clone());
        assert!(DynamicsSnapshot::capture(&world) == after);
        undo(&mut world, false);
        assert!(DynamicsSnapshot::capture(&world) == before);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), 0);
    }

    #[test]
    fn capsule_wireframe_covers_caps_and_projection_rejects_hidden_points() {
        let gizmo = DynamicsGizmo::Shape {
            id: "body:tip".into(),
            label: "tip".into(),
            joint: "tip".into(),
            kind: DynamicsBodyKind::Dynamic,
            shape: DynamicsShape::Capsule {
                radius: 0.1,
                half_height: 0.2,
            },
            position: [0.0; 3],
            rotation: [0.0, 0.0, 0.0, 1.0],
        };
        let segments = gizmo_segments(&gizmo);
        assert!(
            segments
                .iter()
                .flat_map(|(a, b)| [a.y, b.y])
                .any(|y| (y - 0.3).abs() < 1e-6)
        );
        assert!(
            segments
                .iter()
                .flat_map(|(a, b)| [a.y, b.y])
                .any(|y| (y + 0.3).abs() < 1e-6)
        );
        let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(100.0, 100.0));
        assert!(project_gizmo_point(Mat4::IDENTITY, rect, Vec3::new(0.0, 0.0, -0.1)).is_none());
        assert!(project_gizmo_point(Mat4::IDENTITY, rect, Vec3::new(0.0, 0.0, 0.5)).is_some());
        let (a, b) = project_gizmo_segment(
            Mat4::IDENTITY,
            rect,
            Vec3::new(-0.5, 0.0, -0.5),
            Vec3::new(0.5, 0.0, 0.5),
        )
        .expect("clipped crossing");
        assert_eq!(a, egui::pos2(50.0, 50.0));
        assert_eq!(b, egui::pos2(75.0, 50.0));
        assert_eq!(
            segment_distance_squared(egui::pos2(5.0, 2.0), egui::pos2(0.0, 0.0), egui::pos2(10.0, 0.0)),
            4.0
        );
    }

    #[test]
    fn every_authoring_method_is_one_complete_undo_transaction() {
        let mut world = World::new();
        // Dispatch stamps each successful edit-scene call into the change log with the frame
        // count, as it does in the editor app, so the world needs the app clock.
        world.init_resource::<regia_app::prelude::Time>();
        agent_add_layer(&mut world, &json!({"name":"secondary"})).expect("layer");
        let rig = world.resource::<AnimEditor>().rig.as_ref().expect("rig").clone();
        let mut extension = regia_agent::extension::AgentExtension::new();
        for (schema, handler) in methods() {
            extension.register(schema, handler);
        }
        world.insert_resource(extension);
        for (name, params) in [
            ("editor.anim_dynamics_list", json!({})),
            ("editor.anim_dynamics_gizmos", json!({"layer":1})),
        ] {
            assert!(matches!(
                regia_agent::call_local(&mut world, name, params, None),
                regia_agent::LocalReply::Done(Ok(_))
            ));
        }
        let cases: Vec<(&str, Value)> = vec![
            (
                "editor.anim_dynamics_set_layer",
                json!({"layer":1,"gravity":[0.0,-4.0,0.0]}),
            ),
            (
                "editor.anim_dynamics_add_body",
                json!({"layer":1,"name":"tip","joint":rig.skeleton.joint_names[1]}),
            ),
            (
                "editor.anim_dynamics_add_articulation",
                json!({"layer":1,"name":"chain","joints":[rig.skeleton.joint_names[0]]}),
            ),
            ("editor.anim_dynamics_add_wind", json!({"layer":1,"name":"wind"})),
            (
                "editor.anim_dynamics_add_joint",
                json!({"layer":1,"name":"pull","actor1":"tip"}),
            ),
            (
                "editor.anim_dynamics_edit_shape",
                json!({"layer":1,"body":"tip","shape":{"kind":"sphere","radius":0.2}}),
            ),
            ("editor.anim_dynamics_add_layer", json!({"name":"extra"})),
            ("editor.anim_dynamics_remove_layer", json!({"layer":"extra"})),
            ("editor.anim_dynamics_bake", json!({"layer":1,"to":2})),
            ("editor.anim_dynamics_flatten", json!({"layer":1,"to":2})),
        ];
        for (action, params) in cases {
            let before = DynamicsSnapshot::capture(&world);
            let depth = world.resource::<UndoStack>().undo_depth();
            let reply = regia_agent::call_local(&mut world, action, params.clone(), None);
            assert!(
                matches!(reply, regia_agent::LocalReply::Done(Ok(_))),
                "{action}: {reply:?}"
            );
            let after = DynamicsSnapshot::capture(&world);
            assert!(before != after, "{params}");
            assert_eq!(world.resource::<UndoStack>().undo_depth(), depth + 1, "{params}");
            undo(&mut world, false);
            assert!(DynamicsSnapshot::capture(&world) == before, "undo {params}");
            undo(&mut world, true);
            assert!(DynamicsSnapshot::capture(&world) == after, "redo {params}");
        }
        for (schema, _) in methods() {
            if schema.mutating {
                assert_eq!(schema.permission, Permission::EditScene);
            }
            for parameter in schema.params.iter().filter(|p| p.name == "layer") {
                assert_eq!(parameter.kind, "string|integer");
            }
        }
    }

    #[test]
    fn joint_parameters_preserve_swing_geometry_and_drive_targets() {
        let limits = parse_joint_limits(&json!({"swing_type":"pyramid", "swing1":{"low":0.1,"high":0.5}, "drive_target_position":[0.25,0.0,0.0], "drive_target_rotation":[0.0,0.0,1.0,0.0]}), JointAxisLimits::all_locked()).expect("limits");
        assert_eq!(limits.swing_type, DynamicsSwingType::Pyramid);
        assert_eq!(limits.drive_target_position, [0.25, 0.0, 0.0]);
        assert_eq!(limits.drive_target_rotation, [0.0, 0.0, 1.0, 0.0]);
    }

    fn undo(world: &mut World, redo: bool) {
        let mut history = world.remove_resource::<UndoStack>().expect("history");
        assert!(if redo {
            history.redo(world)
        } else {
            history.undo(world)
        });
        world.insert_resource(history);
    }

    #[test]
    fn authoring_and_bake_restore_stack_and_clip_on_undo_redo() {
        let mut world = World::new();
        world.init_resource::<AnimEditor>();
        world.init_resource::<UndoStack>();
        agent_list(&mut world, &json!({})).expect("base");
        agent_add_layer(&mut world, &json!({"name": "secondary"})).expect("layer");
        let before = agent_list(&mut world, &json!({})).expect("before");
        let rig = world.resource_mut::<AnimEditor>().rig_or_demo().clone();
        agent_add_body(
            &mut world,
            &json!({"layer": 1, "name": "tip", "joint": rig.skeleton.joint_names[1]}),
        )
        .expect("body");
        let after = agent_list(&mut world, &json!({})).expect("after");
        undo(&mut world, false);
        assert_eq!(agent_list(&mut world, &json!({})).expect("undo body"), before);
        undo(&mut world, true);
        assert_eq!(agent_list(&mut world, &json!({})).expect("redo body"), after);
        let (_, clip_name, clip_before) = current_rig_and_clip(&mut world, None).expect("clip");
        agent_flatten(&mut world, &json!({"layer": 1, "to": 4})).expect("flatten");
        let flat = agent_list(&mut world, &json!({})).expect("flat");
        undo(&mut world, false);
        assert_eq!(agent_list(&mut world, &json!({})).expect("undo flatten"), after);
        assert_eq!(
            world
                .resource::<AnimEditor>()
                .rig
                .as_ref()
                .expect("rig")
                .clip(&clip_name),
            Some(&clip_before)
        );
        undo(&mut world, true);
        assert_eq!(agent_list(&mut world, &json!({})).expect("redo flatten"), flat);
    }

    #[test]
    fn rejected_duplicate_body_preserves_state_and_history() {
        let mut world = World::new();
        world.init_resource::<UndoStack>();
        agent_add_layer(&mut world, &json!({"name":"secondary"})).expect("layer");
        let (rig, _, _) = current_rig_and_clip(&mut world, None).expect("rig");
        let params = json!({"layer":1,"name":"tip","joint":rig.skeleton.joint_names[1]});
        agent_add_body(&mut world, &params).expect("first body");
        let before = agent_list(&mut world, &json!({})).expect("before");
        let depth = world.resource::<UndoStack>().undo_depth();
        let error = agent_add_body(&mut world, &params).expect_err("duplicate body");
        assert_eq!(
            error
                .data
                .as_ref()
                .and_then(|data| data.get("reason"))
                .and_then(Value::as_str),
            Some("bad_setting")
        );
        assert_eq!(agent_list(&mut world, &json!({})).expect("after"), before);
        assert_eq!(world.resource::<UndoStack>().undo_depth(), depth);
    }

    #[test]
    fn rejected_layer_edit_is_atomic() {
        let mut world = World::new();
        agent_add_layer(&mut world, &json!({"name": "secondary"})).expect("layer");
        let before = agent_list(&mut world, &json!({})).expect("before");
        assert!(agent_set_layer(&mut world, &json!({"layer": 1, "enabled": false, "substeps": 0})).is_err());
        assert_eq!(agent_list(&mut world, &json!({})).expect("after"), before);
    }

    #[test]
    fn editor_dynamics_agent_full_authoring_gizmo_bake_and_undo_roundtrip() {
        let mut world = World::new();
        world.init_resource::<AnimEditor>();
        world.init_resource::<UndoStack>();

        // List initializes the default Base layer on the demo rig.
        let listed = agent_list(&mut world, &json!({})).expect("list");
        assert_eq!(listed["layers"].as_array().expect("layers").len(), 1);

        // Add a dynamics layer.
        let added = agent_add_layer(&mut world, &json!({ "name": "Secondary", "kind": "dynamics" }))
            .expect("add layer");
        assert_eq!(added["index"], 1);

        // Add an anchored body + wind + world attractor.
        let rig = world.resource_mut::<AnimEditor>().rig_or_demo().clone();
        let joint0 = rig.skeleton.joint_names[1].clone();
        agent_add_body(
            &mut world,
            &json!({
                "layer": "Secondary",
                "name": "flap",
                "joint": joint0,
                "kind": "anchored",
                "anchor_joint": {
                    "swing1": { "low": -0.8, "high": 0.8 },
                    "angular_drive": { "stiffness": 10.0, "damping": 1.0, "max_force": 80.0 }
                }
            }),
        )
        .expect("add body");

        agent_add_wind(
            &mut world,
            &json!({ "layer": "Secondary", "name": "gust", "strength": 4.0 }),
        )
        .expect("add wind");

        agent_add_joint(
            &mut world,
            &json!({
                "layer": "Secondary",
                "name": "pull",
                "actor1": "flap",
                "local_pose0": [0.5, 1.0, 0.0]
            }),
        )
        .expect("add attractor");

        // Edit body shape.
        let edited = agent_edit_shape(
            &mut world,
            &json!({
                "layer": "Secondary",
                "body": "flap",
                "shape": { "kind": "capsule", "radius": 0.08, "half_height": 0.2 },
                "offset": [0.1, 0.0, 0.0]
            }),
        )
        .expect("edit shape");
        assert_eq!(edited["offset"][0].as_f64(), Some(f64::from(0.1_f32)));

        // Inspect gizmos (shown by default, hidden when show_gizmos = false).
        let g_on = agent_gizmos(&mut world, &json!({ "layer": "Secondary" })).expect("gizmos on");
        assert_eq!(g_on["visible"], true);
        assert!(g_on["count"].as_u64().expect("count") >= 3);

        agent_set_layer(&mut world, &json!({ "layer": "Secondary", "show_gizmos": false }))
            .expect("hide gizmos");
        let g_off = agent_gizmos(&mut world, &json!({ "layer": "Secondary" })).expect("gizmos off");
        assert_eq!(g_off["visible"], false);
        assert_eq!(g_off["count"], 0);

        // Flatten down to Base (writes ordinary keys + records one undo entry).
        let flat = agent_flatten(
            &mut world,
            &json!({ "layer": "Secondary", "from": 0, "to": 20, "mode": "on_twos" }),
        )
        .expect("flatten");
        assert_eq!(flat["remaining_layers"], 1);
        assert_eq!(flat["key_frame_count"], 11);
        let mut undo = world.remove_resource::<UndoStack>().expect("undo stack");
        assert!(undo.undo(&mut world), "flatten must be undoable");
        world.insert_resource(undo);
    }

    fn joint_rotation(clip: &AnimationClip, joint: u32, time: f32) -> Option<regia_core::math::Quat> {
        clip.tracks
            .iter()
            .find(|track| track.joint == joint)
            .map(|track| track.rotations.sample(time))
    }

    /// A bake or flatten writes over the clip it names, so the layers must be evaluated over that
    /// clip and not over the one the stack was first seeded with.
    #[test]
    fn bake_and_flatten_evaluate_the_clip_they_write() {
        for (action, ui) in [
            ("bake", false),
            ("flatten", false),
            ("bake", true),
            ("flatten", true),
        ] {
            let mut world = World::new();
            world.init_resource::<UndoStack>();
            agent_add_layer(&mut world, &json!({"name":"secondary"})).expect("layer");
            agent_add_body(&mut world, &json!({"layer":1,"name":"tip","joint":"hand_r"})).expect("body");
            let (rig, seed, _) = current_rig_and_clip(&mut world, None).expect("rig");
            assert_eq!(seed, "Idle", "the stack is seeded with another clip");
            let (_, _, before) = current_rig_and_clip(&mut world, Some("Walk")).expect("walk");
            let params = json!({"layer":1,"clip":"Walk"});
            if ui {
                let flatten = action == "flatten";
                perform_bake_or_flatten(
                    &mut world,
                    &rig.name,
                    &rig.source,
                    "Walk",
                    &rig.skeleton,
                    1,
                    flatten,
                )
                .expect("button");
            } else if action == "bake" {
                agent_bake(&mut world, &params).expect("bake");
            } else {
                agent_flatten(&mut world, &params).expect("flatten");
            }
            let (_, _, after) = current_rig_and_clip(&mut world, Some("Walk")).expect("walk");
            let thigh = rig.skeleton.joint_index("thigh_l").expect("thigh_l");
            for time in [0.1, 0.25, 0.4] {
                let was = joint_rotation(&before, thigh, time).expect("walk moves the thigh");
                let now = joint_rotation(&after, thigh, time).expect("the thigh keeps its keys");
                assert!(
                    was.dot(now).abs() > 0.999,
                    "{action} (button: {ui}) at {time} s: {was:?} became {now:?}"
                );
            }
        }
    }

    /// Keys changed after the stack was made are part of the next bake.
    #[test]
    fn bake_keeps_edits_made_to_the_clip_after_the_stack_was_seeded() {
        let mut world = World::new();
        world.init_resource::<UndoStack>();
        agent_add_layer(&mut world, &json!({"name":"secondary"})).expect("layer");
        agent_add_body(&mut world, &json!({"layer":1,"name":"tip","joint":"hand_r"})).expect("body");
        let (rig, name, before) = current_rig_and_clip(&mut world, None).expect("rig");
        let (_, _, walk) = current_rig_and_clip(&mut world, Some("Walk")).expect("walk");
        let mut edited = (*walk).clone();
        edited.name.clone_from(&name);
        ClipKeyEdit::new(
            "edit keys".into(),
            rig.source.clone(),
            name.clone(),
            before,
            Arc::new(edited),
        )
        .apply(&mut world);
        agent_bake(&mut world, &json!({"layer":1})).expect("bake");
        let (_, _, after) = current_rig_and_clip(&mut world, None).expect("after");
        let thigh = rig.skeleton.joint_index("thigh_l").expect("thigh_l");
        let want = joint_rotation(&walk, thigh, 0.25).expect("walk moves the thigh");
        let now = joint_rotation(&after, thigh, 0.25).expect("the edit's keys survive");
        assert!(want.dot(now).abs() > 0.999, "{want:?} became {now:?}");
    }

    /// The clip a bake wrote already holds every layer below the baked one: a later bake starts
    /// from the clip under the layers again, so an additive layer is not added twice, also after
    /// an undo and after working on another clip.
    #[test]
    fn a_second_bake_adds_no_layer_twice() {
        let mut world = World::new();
        world.init_resource::<UndoStack>();
        world.init_resource::<AnimEditor>();
        world.resource_mut::<AnimEditor>().ui.clip = Some("Walk".into());
        agent_add_layer(
            &mut world,
            &json!({"name":"add","kind":"keyframe","blend_mode":"additive","weight":0.5}),
        )
        .expect("additive");
        for (layer, joint) in [(2, "hand_r"), (3, "hand_l")] {
            agent_add_layer(&mut world, &json!({"name":format!("dyn {layer}")})).expect("layer");
            agent_add_body(&mut world, &json!({"layer":layer,"name":"tip","joint":joint})).expect("body");
        }
        let (rig, _, _) = current_rig_and_clip(&mut world, None).expect("rig");
        let thigh = rig.skeleton.joint_index("thigh_l").expect("thigh_l");
        let sample = |world: &mut World| {
            let (_, _, clip) = current_rig_and_clip(world, Some("Walk")).expect("walk");
            joint_rotation(&clip, thigh, 0.25).expect("thigh")
        };
        agent_bake(&mut world, &json!({"layer":2})).expect("first bake");
        let first = sample(&mut world);
        agent_bake(&mut world, &json!({"layer":3})).expect("second bake");
        let second = sample(&mut world);
        assert!(first.dot(second).abs() > 0.99999, "{first:?} became {second:?}");
        undo(&mut world, false);
        agent_bake(&mut world, &json!({"layer":3,"clip":"Idle"})).expect("another clip");
        undo(&mut world, false);
        agent_bake(&mut world, &json!({"layer":3})).expect("bake again");
        let again = sample(&mut world);
        assert!(first.dot(again).abs() > 0.99999, "{first:?} became {again:?}");
    }

    /// Picking Cone on asymmetric Pyramid limits gives limits a cone accepts, so the pick stays.
    #[test]
    fn picking_cone_makes_asymmetric_swing_limits_symmetric() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        const SIZE: [f32; 2] = [900.0, 700.0];
        let mut limits = JointAxisLimits::all_locked();
        limits.swing_type = DynamicsSwingType::Pyramid;
        limits.swing1 = AxisMotion::Limited { low: -0.2, high: 0.6 };
        let mut modified = false;
        let ctx = egui::Context::default();
        tab_to(&ctx, SIZE, "Cone", false, 60, |ui| {
            draw_joint_limits_editor(ui, &mut limits, &mut modified);
        });
        frame(
            &ctx,
            SIZE,
            vec![key(egui::Key::Space, egui::Modifiers::NONE)],
            |ui| draw_joint_limits_editor(ui, &mut limits, &mut modified),
        );
        assert!(modified);
        assert_eq!(limits.swing_type, DynamicsSwingType::Cone);
        assert!(limits.validate().is_ok(), "{:?}", limits.validate());
        assert_eq!(limits.swing1, AxisMotion::Limited { low: -0.6, high: 0.6 });
    }
}
