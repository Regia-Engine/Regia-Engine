// SPDX-License-Identifier: MPL-2.0
//! Pose controls in the Clip panel.

use regia_animation::rig_graph::PosePreset;
use regia_ecs::prelude::*;

use super::{
    PoseLibrary, PoseLibraryError, PoseWrite, apply_pose, copy_pose, document_mirror, mirror_pose,
    paste_pose, save_pose,
};
use crate::anim::viewport_tools::AnimViewportTools;
use crate::canvas_keys::{ListKeys, RowKey, first_in_this_frame, list_rows};
use crate::rig_graph_panel::RigGraphEditor;

#[derive(Resource)]
struct PanelState {
    name: String,
    blend: f32,
    mirror_paste: bool,
    selected: Option<(usize, String)>,
    rows: ListKeys,
}

impl Default for PanelState {
    fn default() -> Self {
        Self {
            name: String::new(),
            blend: 1.0,
            mirror_paste: false,
            selected: None,
            rows: ListKeys::default(),
        }
    }
}

enum Action {
    Copy,
    Paste,
    Mirror,
    Save(String),
    Apply(String),
}

/// A pose action to run once the Clip panel restores the animation editor resource.
pub(crate) struct Request {
    action: Action,
    blend: f32,
    mirror_paste: bool,
}

impl Request {
    /// Runs the same pose operation as the agent method and reports a refusal in the panel.
    pub(crate) fn run(self, world: &mut World) {
        let write = PoseWrite {
            blend: self.blend,
            ..PoseWrite::default()
        };
        let result = match self.action {
            Action::Copy => copy_pose(world, None, None).map(drop),
            Action::Paste => {
                let mirror = self.mirror_paste.then(|| document_mirror(world)).transpose();
                mirror.and_then(|mirror| paste_pose(world, &PoseWrite { mirror, ..write }).map(drop))
            }
            Action::Mirror => mirror_pose(world, &write).map(drop),
            Action::Save(name) => save_pose(world, &name, None, None).map(|_| {
                if let Some(mut state) = world.get_resource_mut::<PanelState>() {
                    state.name.clear();
                }
            }),
            Action::Apply(name) => apply_pose(world, &name, &write).map(drop),
        };
        if let Err(error) = result {
            world.get_resource_or_insert_with(PoseLibrary::default).toast = error_text(&error);
        }
    }
}

fn error_text(error: &PoseLibraryError) -> String {
    match error.code.as_str() {
        "empty_clipboard" => tr!("ed-anim-pose-empty-clipboard", "Copy a pose to enable pasting."),
        "rig_not_open" => tr!(
            "ed-anim-pose-open-rig-graph",
            "Open a Rig Graph document to use saved poses."
        ),
        "duplicate_pose" => tr!("ed-anim-pose-duplicate", "A saved pose already has that name."),
        "no_mirror_setup" => tr!(
            "ed-anim-pose-mirror-setup-needed",
            "Configure mirroring in the Rig Graph."
        ),
        "bad_mirror" => tr!(
            "ed-anim-pose-bad-mirror",
            "The mirror setup does not match the preview rig."
        ),
        "no_matching_joints" => tr!(
            "ed-anim-pose-no-match",
            "The pose has no matches for the target joints."
        ),
        _ => tr!(
            "ed-anim-pose-action-failed",
            "Could not use the pose ({ $reason }).",
            reason = error.code
        ),
    }
}

/// Draws the pose library with a bounded list of the open document's presets.
#[tracing::instrument(target = "regia_editor", skip_all, name = "anim_pose_panel")]
pub(crate) fn draw(ui: &mut egui::Ui, world: &mut World, joint: Option<&str>) -> Option<Request> {
    world.init_resource::<PanelState>();
    world.resource_scope(|world, mut state: Mut<PanelState>| {
        let doc = world
            .get_resource::<RigGraphEditor>()
            .and_then(|rig| rig.doc.as_ref());
        let library = world.get_resource::<PoseLibrary>();
        let can_paste = library.is_some_and(|l| l.clipboard.is_some());
        let can_mirror = doc.is_some_and(|d| d.mirror.is_some());
        let has_tool_selection = world
            .get_resource::<AnimViewportTools>()
            .is_some_and(|tools| !tools.selection.is_empty());

        ui.horizontal_wrapped(|ui| {
            ui.strong(tr!("ed-anim-pose-library", "Pose library"));
            let scope = if has_tool_selection {
                tr!("ed-anim-pose-selection-set", "Selection set")
            } else if let Some(joint) = joint {
                tr!(
                    "ed-anim-pose-selected-joint",
                    "Selected joint { $joint }",
                    joint = joint
                )
            } else {
                tr!("ed-anim-pose-all-joints", "All joints")
            };
            ui.weak(scope);
        });
        let mut action = clipboard_row(ui, &mut state, can_paste, can_mirror);
        if let Some(doc) = doc {
            action = saved_poses(ui, &mut state, &doc.poses).or(action);
        } else {
            state.selected = None;
            ui.weak(tr!(
                "ed-anim-pose-open-rig-graph",
                "Open a Rig Graph document to use saved poses."
            ));
        }
        if let Some(library) = library
            && !library.toast.is_empty()
        {
            let status = ui.label(&library.toast);
            status.ctx.accesskit_node_builder(status.id, |node| {
                node.set_role(egui::accesskit::Role::Status);
                node.set_label(library.toast.as_str());
                node.set_live(egui::accesskit::Live::Polite);
            });
        }
        let action = action?;
        first_in_this_frame(ui, egui::Id::new("anim-pose-action")).then_some(Request {
            action,
            blend: state.blend,
            mirror_paste: state.mirror_paste,
        })
    })
}

fn clipboard_row(
    ui: &mut egui::Ui,
    state: &mut PanelState,
    can_paste: bool,
    can_mirror: bool,
) -> Option<Action> {
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        if ui.button(tr!("ed-anim-pose-copy", "Copy pose")).clicked() {
            action = Some(Action::Copy);
        }
        if ui
            .add_enabled(
                can_paste,
                egui::Button::new(tr!("ed-anim-pose-paste", "Paste pose")),
            )
            .on_disabled_hover_text(tr!(
                "ed-anim-pose-empty-clipboard",
                "Copy a pose to enable pasting."
            ))
            .clicked()
        {
            action = Some(Action::Paste);
        }
        let mut mirrored = state.mirror_paste && can_mirror;
        let mirror_help = tr!(
            "ed-anim-pose-mirror-setup-needed",
            "Configure mirroring in the Rig Graph."
        );
        if ui
            .add_enabled(
                can_mirror,
                egui::Checkbox::new(
                    &mut mirrored,
                    tr!("ed-anim-pose-mirror-paste", "Mirror pasted pose"),
                ),
            )
            .on_disabled_hover_text(&mirror_help)
            .changed()
            && first_in_this_frame(ui, egui::Id::new("anim-pose-mirror-paste"))
        {
            state.mirror_paste = mirrored;
        }
        state.mirror_paste &= can_mirror;
        if ui
            .add_enabled(
                can_mirror,
                egui::Button::new(tr!("ed-anim-pose-mirror", "Mirror pose")),
            )
            .on_disabled_hover_text(mirror_help)
            .clicked()
        {
            action = Some(Action::Mirror);
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.add(
            egui::Slider::new(&mut state.blend, 0.0..=1.0)
                .step_by(0.01)
                .fixed_decimals(2)
                .text(tr!("ed-anim-pose-blend", "Blend amount")),
        );
    });
    action
}

fn saved_poses(ui: &mut egui::Ui, state: &mut PanelState, poses: &[PosePreset]) -> Option<Action> {
    let mut action = None;
    state.selected = state
        .selected
        .take()
        .filter(|(index, name)| poses.get(*index).is_some_and(|pose| &pose.name == name));
    ui.horizontal_wrapped(|ui| {
        let name = tr!("ed-anim-pose-name", "Pose name");
        let field = ui.add(crate::controls::floor_singleline(ui, &mut state.name).hint_text(&name));
        crate::a11y_audit::name(field, egui::WidgetType::TextEdit, &name);
        if ui
            .add_enabled(
                !state.name.trim().is_empty(),
                egui::Button::new(tr!("ed-anim-pose-save", "Save pose")),
            )
            .clicked()
        {
            action = Some(Action::Save(state.name.clone()));
        }
        if ui
            .add_enabled(
                state.selected.is_some(),
                egui::Button::new(tr!("ed-anim-pose-apply", "Apply pose")),
            )
            .clicked()
            && let Some((_, name)) = &state.selected
        {
            action = Some(Action::Apply(name.clone()));
        }
    });
    if !poses.is_empty() {
        ui.label(tr!("ed-anim-pose-saved-list", "Saved poses"));
        let pitch = ui.spacing().interact_size.y + ui.spacing().item_spacing.y;
        let selected = state.selected.as_ref().map(|(index, _)| *index);
        for event in list_rows(
            ui,
            "anim-saved-poses",
            &mut state.rows,
            poses.len(),
            pitch * poses.len().min(3) as f32,
            selected,
            &|index| {
                let name = &poses[index].name;
                if crate::a11y_bridge::spoken(name) {
                    name.clone()
                } else {
                    tr!(
                        "ed-anim-pose-saved-row",
                        "Pose { $row } { $name }",
                        row = index + 1,
                        name = name
                    )
                }
            },
        ) {
            if let RowKey::Activate(index) = event
                && let Some(pose) = poses.get(index)
            {
                state.selected = Some((index, pose.name.clone()));
            }
        }
    }
    action
}
