// SPDX-License-Identifier: MIT
// Portions ported from Fyrox (https://github.com/FyroxEngine/Fyrox, commit 0876f67),
// editor/src/plugins/animation/ruler.rs. Copyright (c) 2019-present Dmitry Stepanov and Fyrox Engine contributors,
// MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! The Clip viewer: pick a clip of the preview rig, scrub or play it on the rig, edit its
//! notifies on the timeline, author named curves and property tracks in the curve editor, set
//! the root-motion mode and see the root's trajectory. These edits land in the rig's
//! `.animedit.ron` sidecar. The pose library saves presets in a Rig Graph document and applies
//! keys to the session's editable clip.
//!
//! The timeline ruler is ported from Fyrox (<https://github.com/FyroxEngine/Fyrox>),
//! `editor/src/plugins/animation/ruler.rs` (`Ruler::draw`: ticks from the shared curve
//! transform's x steps with `"{x:.1}s"` labels, signal markers as triangles on the bottom
//! edge, click/drag to scrub), Copyright (c) 2019-present Dmitry Stepanov and Fyrox Engine
//! contributors, MIT licence (notice in `docs/ported-sources.toml`). Adapted to egui; markers
//! are draggable notifies.

use regia_animation::authoring::{ClipEdits, EditCurve, EditPropertyTrack};
use regia_animation::clip::{AnimationClip, Notify, RootMotionMode};
use regia_animation::curve::{Curve, CurveExtrapolation, CurveKey, CurveKeyKind};
use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;
use regia_render::RenderDevice;

use super::curve_view::{CurveAction, action_of, apply_authored, snap_action};
use super::pose_library::panel as pose_panel;
use super::preview_mesh::{self, MeshSource, View};
use super::view2d::{STANDARD_GRID_SIZE, View2d};
use super::{AnimDocs, AnimEditor, PendingEdit, PreviewRig, apply_pending, clip_for_editing};
use crate::curve_widget;

/// The clip's edits, created from the imported clip when absent (so its imported notifies are
/// kept when the first edit replaces the list).
pub fn clip_edits_mut<'a>(docs: &'a mut AnimDocs, imported: &AnimationClip) -> &'a mut ClipEdits {
    if docs.edits.clip(&imported.name).is_none() {
        let edits = docs.edits.clip_mut(&imported.name);
        edits.notifies = imported.notifies.clone();
    }
    docs.edits.clip_mut(&imported.name)
}

/// Total length of a polyline (the distance travelled, not the net displacement).
#[must_use]
pub fn path_length(path: &[Vec3]) -> f32 {
    path.windows(2).map(|pair| pair[0].distance(pair[1])).sum()
}

/// The root's trajectory over the clip (object space, `samples + 1` points from the origin).
#[must_use]
pub fn root_trajectory(clip: &AnimationClip, samples: usize) -> Vec<Vec3> {
    let mut out = vec![Vec3::ZERO];
    let mut position = Vec3::ZERO;
    let mut yaw = Quat::IDENTITY;
    let n = samples.max(1);
    for i in 0..n {
        let t0 = clip.duration * i as f32 / n as f32;
        let t1 = clip.duration * (i + 1) as f32 / n as f32;
        let Some((dt, dr)) = clip.root_motion_delta(t0, t1, false) else {
            break;
        };
        position += yaw * dt;
        yaw = (yaw * dr).normalize();
        out.push(position);
    }
    out
}

/// Draws the Clip panel.
#[tracing::instrument(target = "regia_editor", skip_all, name = "anim_clip_panel")]
pub fn anim_clip_panel(ui: &mut egui::Ui, world: &mut World, device: Option<&RenderDevice>) {
    let _span = tracing::info_span!("anim_clip_panel").entered();
    if !world.contains_resource::<AnimEditor>() {
        world.init_resource::<AnimEditor>();
    }
    let dt = ui.input(|i| i.stable_dt).clamp(0.0, 0.1);
    // SpaceMouse for the timeline (Timeline mode) and the curves (View2D), spec 29 § 2.3.
    crate::spacemouse_panes::PaneNav::publish(ui.ctx(), world);
    let mut pending = Vec::new();
    let actions = world.resource_scope(|world, mut editor: Mut<AnimEditor>| {
        let editor = &mut *editor;
        let rig = editor.rig_or_demo().clone();
        draw(ui, editor, &rig, device, dt, &mut pending, world)
    });
    apply_pending(world, pending);
    super::dynamics_panel::finish_pending_ui(world);
    if let Some(actions) = actions {
        if let Some(path) = actions.save {
            super::graph_panel::perform(world, super::graph_panel::PanelAction::SaveEdits(path));
        }
        if let Some(pose) = actions.pose {
            pose.run(world);
            ui.ctx().request_repaint();
        }
    }
    if world.resource::<AnimEditor>().ui.clip_playing {
        ui.ctx().request_repaint();
    }
}

struct ClipActions {
    save: Option<Option<String>>,
    pose: Option<pose_panel::Request>,
}

fn draw(
    ui: &mut egui::Ui,
    editor: &mut AnimEditor,
    rig: &PreviewRig,
    device: Option<&RenderDevice>,
    dt: f32,
    pending: &mut Vec<PendingEdit>,
    world: &mut World,
) -> Option<ClipActions> {
    let mut save = None;
    let names = rig.clip_names();
    if editor.ui.clip.as_ref().is_none_or(|c| !names.contains(c)) {
        editor.ui.clip = names.first().cloned();
    }
    let Some(clip_name) = editor.ui.clip.clone() else {
        ui.weak(tr!(
            "ed-anim-the-preview-rig-has-no",
            "The preview rig has no clips."
        ));
        return None;
    };
    let imported = rig.clip(&clip_name).cloned()?;
    let clip = clip_for_editing(&imported, &editor.docs.edits);
    // Once per frame: egui can run the panel twice in one frame (a discarded pass).
    let frame_nr = ui.ctx().cumulative_frame_nr();
    let advanced_id = egui::Id::new("anim-clip-advanced-frame");
    let fresh_frame = ui.data(|d| d.get_temp::<u64>(advanced_id)) != Some(frame_nr);
    if editor.ui.clip_playing && fresh_frame {
        ui.data_mut(|d| d.insert_temp(advanced_id, frame_nr));
        // Speed, loop / once / ping-pong over the trimmed range (P-207, P-213).
        let mut playing = true;
        editor.ui.scrub = editor
            .ui
            .clip_preview
            .advance(editor.ui.scrub, dt, clip.duration, &mut playing);
        editor.ui.clip_playing = playing;
    }
    let revision = editor.revision;
    editor
        .preview
        .sample_clip(rig, &editor.docs, revision, &clip_name, editor.ui.scrub);

    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!("ed-anim-clip", "Clip"));
        let combo = egui::ComboBox::from_id_salt("anim-clip")
            .selected_text(clip_name.as_str())
            .show_ui(ui, |ui| {
                // Search and sort (P-216), then a screenful at a time (ADR-7306): a project can
                // hold thousands of clips.
                let search = ui.add(
                    crate::controls::floor_singleline(ui, &mut editor.ui.clip_list.filter)
                        .hint_text(tr!("ed-anim-search-clips", "Search clips"))
                        .desired_width(160.0),
                );
                crate::a11y_audit::name(
                    search,
                    egui::WidgetType::TextEdit,
                    &tr!("ed-anim-search-clips", "Search clips"),
                );
                ui.horizontal(|ui| {
                    ui.weak(tr!("ed-anim-sort", "Sort"));
                    for sort in super::clip_preview::ClipSort::ALL {
                        ui.selectable_value(&mut editor.ui.clip_list.sort, sort, sort.label());
                    }
                });
                let listed = editor.ui.clip_list.list(rig);
                if listed.is_empty() {
                    ui.weak(tr!("ed-anim-no-clip-matches", "No clip matches."));
                }
                let mut picked = None;
                crate::virtual_list::rows(
                    ui,
                    "anim-clip-rows",
                    listed.len(),
                    crate::virtual_list::DROP_DOWN_HEIGHT,
                    |ui, i| {
                        let n = &listed[i];
                        let length = rig.clip(n).map_or(0.0, |c| c.duration);
                        if ui
                            .selectable_label(
                                n == &clip_name,
                                tr!(
                                    "ed-anim-s",
                                    "{ $n }  ({ $length } s)",
                                    n = n,
                                    length = format!("{:.2}", length)
                                ),
                            )
                            .clicked()
                        {
                            picked = Some(n.clone());
                        }
                    },
                );
                if let Some(n) = picked {
                    editor.ui.clip_list.picked(&n);
                    editor.ui.clip = Some(n);
                    editor.ui.scrub = 0.0;
                    editor.ui.selected_notify = None;
                    editor.ui.curve = None;
                    editor.ui.clip_preview.range = None;
                }
            });
        crate::a11y_audit::name(
            combo.response,
            egui::WidgetType::ComboBox,
            &tr!("ed-anim-clip", "Clip"),
        );
        let label = if editor.ui.clip_playing {
            tr!("ed-anim-pause", "Pause")
        } else {
            tr!("ed-anim-play", "Play")
        };
        if ui.button(label).clicked() {
            let (start, end) = editor.ui.clip_preview.range_of(clip.duration);
            // A once-through preview that ended starts over.
            if !editor.ui.clip_playing
                && editor.ui.clip_preview.looping == super::clip_preview::ClipLoop::Once
                && editor.ui.scrub >= end
            {
                editor.ui.scrub = start;
            }
            editor.ui.clip_playing = !editor.ui.clip_playing;
        }
        ui.monospace(tr!(
            "ed-anim-s-2",
            "{ $scrub } / { $duration } s",
            scrub = format!("{:.3}", editor.ui.scrub),
            duration = format!("{:.3}", clip.duration)
        ));
        ui.separator();
        ui.label(tr!("ed-anim-root-motion", "Root motion"));
        let current = clip.root_motion.as_ref().map_or(RootMotionMode::None, |r| r.mode);
        for mode in [
            RootMotionMode::None,
            RootMotionMode::XZ,
            RootMotionMode::XYZ,
            RootMotionMode::Yaw,
        ] {
            if ui
                .selectable_label(current == mode, root_motion_label(mode))
                .clicked()
            {
                let imported = (*imported).clone();
                pending.push(PendingEdit::new("set root motion", None, move |d| {
                    clip_edits_mut(d, &imported).root_motion = Some(mode);
                    Ok(())
                }));
            }
        }
        ui.separator();
        match &editor.edits_path {
            Some(p) => ui.weak(p.display().to_string()),
            None => ui.weak(tr!("ed-anim-no-animedit-ron-path", "(no .animedit.ron path)")),
        };
        if editor.edits_dirty() {
            ui.colored_label(
                crate::theme::ui_tokens(ui.ctx()).accents.unsaved,
                tr!("ed-anim-unsaved", "· unsaved"),
            );
        }
        let path_id = egui::Id::new("anim-edits-path");
        let mut path: String = ui.data(|d| d.get_temp(path_id)).unwrap_or_default();
        ui.add(
            crate::controls::floor_singleline(ui, &mut path)
                .hint_text(tr!("ed-anim-x-animedit-ron", "x.animedit.ron"))
                .desired_width(120.0),
        );
        if ui.button(tr!("ed-anim-save-edits", "Save edits")).clicked() {
            save = Some((!path.is_empty()).then(|| path.clone()));
        }
        ui.data_mut(|d| d.insert_temp(path_id, path));
    });
    playback_ui(ui, editor, &clip);

    egui::Panel::right("anim-clip-preview")
        .resizable(true)
        .default_size(280.0)
        .show(ui, |ui| {
            let skeleton = rig.edited_skeleton(&editor.docs.edits);
            let globals = editor.preview.globals(&skeleton);
            let mut orbit = editor.preview.orbit;
            let source = MeshSource::for_rig(world, rig);
            let mut appearance = preview_mesh::controls(ui, world, View::Clip, &rig.skeleton, source);
            let options = &editor.ui.clip_preview;
            let ghosts = super::clip_preview::ghost_globals(options, &clip, &skeleton, editor.ui.scrub);
            // Onion skins render as translucent copies of the skinned mesh (P-211).
            appearance.ghosts =
                super::clip_preview::ghost_meshes(&crate::theme::ui_tokens(ui.ctx()), options, &ghosts);
            let height = ui.available_height() * 0.6;
            let viewport = ui
                .allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
                    super::preview::skinned_widget(
                        ui,
                        "anim-clip-preview",
                        (&skeleton, &globals),
                        &mut orbit,
                        editor.ui.selected_joint,
                        &appearance,
                        device,
                    )
                })
                .inner;
            if viewport.joint.is_some() {
                editor.ui.selected_joint = viewport.joint;
            }
            // The root-motion floor over the preview (P-215), and the onion skins as bone lines
            // when no surface rendered them or the bones are shown.
            let options = &editor.ui.clip_preview;
            let ghost_lines: &[(i32, Vec<_>)] = if viewport.surface && !appearance.bones {
                &[]
            } else {
                &ghosts
            };
            let floor = options.root_floor.then(|| {
                let (_, radius) = super::preview::rig_bounds(&globals);
                let spacing = (radius * 0.5).max(0.05);
                super::clip_preview::floor_lines(
                    &clip,
                    options.range_of(clip.duration),
                    editor.ui.scrub,
                    spacing,
                    6,
                )
            });
            super::clip_preview::paint_overlays_projected(
                &ui.painter_at(viewport.rect),
                (viewport.rect, viewport.projection),
                &skeleton,
                &globals,
                options,
                floor.as_ref(),
                ghost_lines,
            );
            super::dynamics_panel::paint_gizmos_projected(
                ui,
                (viewport.rect, viewport.projection),
                world,
                rig,
                &clip,
                editor.ui.scrub,
            );
            editor.preview.orbit = orbit;
            ui.separator();
            root_motion_plot(ui, &clip, editor.ui.scrub);
        });

    let pose = egui::CentralPanel::default()
        .show(ui, |ui| {
            editor.ui.timeline_view.position.y = 0.0;
            if let Some(t) = timeline(ui, editor, &clip, &imported, pending) {
                editor.ui.scrub = t.clamp(0.0, clip.duration.max(0.0));
            }
            ui.separator();
            let joint = editor
                .ui
                .selected_joint
                .and_then(|joint| rig.skeleton.joint_names.get(joint as usize))
                .map(String::as_str);
            egui::ScrollArea::vertical()
                .id_salt("anim-clip-body")
                .show(ui, |ui| {
                    let pose = pose_panel::draw(ui, world, joint);
                    ui.separator();
                    notify_inspector(ui, editor, &clip, &imported, pending);
                    super::notify_bindings_panel::show(ui, world);
                    ui.separator();
                    super::dynamics_panel::show(
                        ui,
                        world,
                        rig,
                        &clip_name,
                        editor.ui.selected_joint.map(|j| j as usize),
                    );
                    ui.separator();
                    curves_ui(ui, editor, &clip, &imported, pending);
                    pose
                })
                .inner
        })
        .inner;
    Some(ClipActions { save, pose })
}

/// The playback row: speed, loop mode, the trimmed preview range, onion skins and the
/// root-motion floor (P-207, P-211, P-213, P-215). Every control is a focusable widget.
fn playback_ui(ui: &mut egui::Ui, editor: &mut AnimEditor, clip: &AnimationClip) {
    use super::clip_preview::{ClipLoop, MAX_GHOSTS, MAX_SPEED, MIN_SPEED};
    let options = &mut editor.ui.clip_preview;
    ui.horizontal_wrapped(|ui| {
        let speed = ui.add(
            egui::Slider::new(&mut options.speed, MIN_SPEED..=MAX_SPEED)
                .logarithmic(true)
                .text(tr!("ed-anim-speed", "speed")),
        );
        crate::a11y_audit::name(
            speed,
            egui::WidgetType::Slider,
            &tr!("ed-anim-preview-speed", "Preview speed"),
        );
        for mode in ClipLoop::ALL {
            if ui
                .selectable_label(options.looping == mode, mode.label())
                .clicked()
            {
                options.looping = mode;
                options.reverse = false;
            }
        }
        ui.separator();
        let (mut start, mut end) = options.range_of(clip.duration);
        ui.label(tr!("ed-anim-range", "Range"));
        let a = ui.add(
            egui::DragValue::new(&mut start)
                .speed(0.01)
                .range(0.0..=clip.duration)
                .suffix(" s"), // l10n: verbatim
        );
        let a = crate::a11y_audit::name(
            a,
            egui::WidgetType::DragValue,
            &tr!("ed-anim-preview-range-start", "Preview range start"),
        );
        let b = ui.add(
            egui::DragValue::new(&mut end)
                .speed(0.01)
                .range(0.0..=clip.duration)
                .suffix(" s"), // l10n: verbatim
        );
        let b = crate::a11y_audit::name(
            b,
            egui::WidgetType::DragValue,
            &tr!("ed-anim-preview-range-end", "Preview range end"),
        );
        if (a.changed() || b.changed()) && options.set_range(Some([start, end])).is_err() {
            editor.toast = "the preview range needs its start before its end".into();
        }
        if ui
            .add_enabled(
                options.range.is_some(),
                egui::Button::new(tr!("ed-anim-whole-clip", "Whole clip")),
            )
            .clicked()
        {
            options.range = None;
        }
        ui.separator();
        // Toggles commit once per egui frame: turning onion skins on changes the layout, egui
        // discards that pass, and the rerun sees the same click.
        let mut onion = options.onion.enabled;
        if ui
            .checkbox(&mut onion, tr!("ed-anim-onion-skins", "Onion skins"))
            .changed()
            && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("anim-clip-onion"))
        {
            options.onion.enabled = onion;
        }
        if options.onion.enabled {
            let max = u32::from(MAX_GHOSTS);
            let mut before = u32::from(options.onion.before);
            let mut after = u32::from(options.onion.after);
            let r = ui.add(egui::DragValue::new(&mut before).range(0..=max).prefix("before "));
            crate::a11y_audit::name(
                r,
                egui::WidgetType::DragValue,
                &tr!("ed-anim-ghosts-before", "Ghosts before"),
            );
            let r = ui.add(egui::DragValue::new(&mut after).range(0..=max).prefix("after "));
            crate::a11y_audit::name(
                r,
                egui::WidgetType::DragValue,
                &tr!("ed-anim-ghosts-after", "Ghosts after"),
            );
            options.onion.before = u8::try_from(before).unwrap_or(MAX_GHOSTS);
            options.onion.after = u8::try_from(after).unwrap_or(MAX_GHOSTS);
            let r = ui.add(
                egui::DragValue::new(&mut options.onion.step)
                    .speed(0.005)
                    .range(0.01..=2.0)
                    .prefix("step ")
                    .suffix(" s"), // l10n: verbatim
            );
            crate::a11y_audit::name(
                r,
                egui::WidgetType::DragValue,
                &tr!("ed-anim-ghost-step", "Ghost step"),
            );
            let r = ui.add(
                egui::Slider::new(&mut options.onion.opacity, 0.05..=1.0)
                    .text(tr!("ed-anim-opacity", "opacity")),
            );
            crate::a11y_audit::name(
                r,
                egui::WidgetType::Slider,
                &tr!("ed-anim-ghost-opacity", "Ghost opacity"),
            );
        }
        ui.separator();
        let mut floor = options.root_floor;
        if ui
            .checkbox(&mut floor, tr!("ed-anim-root-motion-floor", "Root-motion floor"))
            .changed()
            && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new("anim-clip-root-floor"))
        {
            options.root_floor = floor;
        }
    });
}

/// The ruler + notify lane. Returns a new playhead time when scrubbed.
fn timeline(
    ui: &mut egui::Ui,
    editor: &mut AnimEditor,
    clip: &AnimationClip,
    imported: &std::sync::Arc<AnimationClip>,
    pending: &mut Vec<PendingEdit>,
) -> Option<f32> {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 64.0),
        egui::Sense::click_and_drag(),
    );
    let view = &mut editor.ui.timeline_view;
    let old_width = view.rect.width();
    view.rect = rect;
    view.scale.y = 1.0;
    // A resize (including egui's first sizing pass) keeps the visible time range.
    if old_width >= 2.0 && (old_width - rect.width()).abs() > 0.5 {
        view.scale.x *= rect.width() / old_width;
    }
    // Fit each clip once when it is first shown (F refits).
    let fit_id = response.id.with(("fitted", clip.name.as_str()));
    let fitted = ui.data(|d| d.get_temp::<bool>(fit_id)).is_some();
    if old_width < 2.0 || !fitted || ui.input(|i| i.key_pressed(egui::Key::F)) {
        view.zoom_to_fit([0.0, -1.0, clip.duration.max(0.1), 1.0], 0.04);
        view.scale.y = 1.0;
        view.position.y = 0.0;
        ui.data_mut(|d| d.insert_temp(fit_id, true));
    }
    // The SpaceMouse twist scrubs, push/pull zooms the time axis (spec 29 § 2.3 Timeline).
    if let Some(t) =
        crate::spacemouse_panes::timeline_in_widget(ui, &response, view, editor.ui.scrub, clip.duration)
    {
        editor.ui.scrub = t;
        view.scale.y = 1.0;
        view.position.y = 0.0;
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, egui::Color32::from_gray(30));
    // Clip extent.
    let x0 = view.to_screen(egui::vec2(0.0, 0.0)).x;
    let x1 = view.to_screen(egui::vec2(clip.duration, 0.0)).x;
    painter.rect_filled(
        egui::Rect::from_x_y_ranges(x0..=x1, rect.top()..=rect.bottom()),
        0.0,
        egui::Color32::from_rgb(36, 42, 52),
    );
    // Ruler ticks (Fyrox: ticks on the lower half, "{x:.1}s" labels).
    for x in view.x_steps(STANDARD_GRID_SIZE) {
        let sx = view.to_screen(egui::vec2(x, 0.0)).x;
        painter.line_segment(
            [
                egui::pos2(sx, rect.top() + 14.0),
                egui::pos2(sx, rect.top() + 24.0),
            ],
            egui::Stroke::new(1.0, egui::Color32::from_gray(150)),
        );
        if sx + 2.0 >= rect.left() && sx <= rect.right() - 28.0 {
            painter.text(
                egui::pos2(sx + 2.0, rect.top()),
                egui::Align2::LEFT_TOP,
                format!("{x:.1}s"),
                egui::FontId::monospace(crate::brand_motion::MIN_TEXT_POINTS),
                egui::Color32::from_gray(170),
            );
        }
    }
    // Notify markers (Fyrox's signals: triangles on the bottom edge).
    let lane_y = rect.bottom() - 4.0;
    let pointer = response.hover_pos();
    let mut hovered = None;
    let mut hovered_grab = None;
    for (i, n) in clip.notifies.iter().enumerate() {
        let x = view.to_screen(egui::vec2(n.time, 0.0)).x;
        let size = 12.0;
        let in_lane = pointer.is_some_and(|p| p.y > lane_y - size - 14.0);
        let colour = if editor.ui.selected_notify == Some(i) {
            crate::theme::ui_tokens(painter.ctx()).accents.select
        } else {
            egui::Color32::from_rgb(70, 110, 190)
        };
        // A ranged notify's window: a bar from its start to its end, with a grip on the end
        // edge. The start edge and the end grip resize it; the body between them moves it.
        let window_end = n
            .duration
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| view.to_screen(egui::vec2(n.time + d, 0.0)).x);
        if let Some(xe) = window_end {
            let bar = egui::Rect::from_x_y_ranges(x..=xe.max(x + 1.0), (lane_y - 9.0)..=(lane_y - 3.0));
            painter.rect_filled(bar, 1.0, colour.gamma_multiply(0.55));
            painter.rect_filled(
                egui::Rect::from_center_size(egui::pos2(xe, lane_y - 6.0), egui::vec2(4.0, 12.0)),
                1.0,
                colour,
            );
        }
        if let Some(p) = pointer.filter(|_| in_lane) {
            let grab = match window_end {
                Some(xe) if (p.x - xe).abs() < 5.0 => Some(NotifyGrab::End),
                Some(_) if (p.x - x).abs() < 4.0 => Some(NotifyGrab::Start),
                Some(xe) if p.x > x && p.x < xe => Some(NotifyGrab::Body {
                    offset: view.to_value(p).x - n.time,
                }),
                _ if (p.x - x).abs() < size * 0.6 => Some(NotifyGrab::Body {
                    offset: view.to_value(p).x - n.time,
                }),
                _ => None,
            };
            if grab.is_some() {
                hovered = Some(i);
                hovered_grab = grab;
            }
        }
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(x - size * 0.5, lane_y - size),
                egui::pos2(x + size * 0.5, lane_y - size),
                egui::pos2(x, lane_y),
            ],
            colour,
            egui::Stroke::NONE,
        ));
        painter.text(
            egui::pos2(x + 7.0, lane_y - size - 2.0),
            egui::Align2::LEFT_BOTTOM,
            &n.name,
            egui::FontId::proportional(crate::brand_motion::MIN_TEXT_POINTS),
            egui::Color32::from_gray(210),
        );
    }
    // The notify list's keyboard focus (FU-5).
    if let Some(n) = editor.ui.notify_keys.focused().and_then(|i| clip.notifies.get(i)) {
        let x = view.to_screen(egui::vec2(n.time, 0.0)).x;
        crate::canvas_keys::focus_ring(
            &painter,
            egui::Rect::from_min_max(egui::pos2(x - 6.0, lane_y - 12.0), egui::pos2(x + 6.0, lane_y)),
        );
    }
    crate::canvas_keys::name_canvas(
        ui.ctx(),
        response.id,
        &format!("Clip timeline canvas, {} notifies", clip.notifies.len()),
    );
    // The trimmed preview range (P-213): shade what is cut and draw the end handle.
    let (range_start, range_end) = editor.ui.clip_preview.range_of(clip.duration);
    let tokens = crate::theme::ui_tokens(painter.ctx());
    let rs = view.to_screen(egui::vec2(range_start, 0.0)).x;
    let re = view.to_screen(egui::vec2(range_end, 0.0)).x;
    for (from, to) in [(x0, rs), (re, x1)] {
        if to > from {
            painter.rect_filled(
                egui::Rect::from_x_y_ranges(from..=to, rect.top()..=rect.bottom()),
                0.0,
                tokens.shade,
            );
        }
    }
    painter.line_segment(
        [egui::pos2(re, rect.top()), egui::pos2(re, rect.bottom())],
        egui::Stroke::new(3.0, tokens.accents.active),
    );
    // The clip-end tab (P-213): drag it to crop the clip, Alt+drag to stretch it.
    let end_tab = clip_end_tab(rect, x1);
    painter.rect_filled(end_tab, 2.0, tokens.accents.select);
    let playhead = view.to_screen(egui::vec2(editor.ui.scrub, 0.0)).x;
    painter.line_segment(
        [
            egui::pos2(playhead, rect.top()),
            egui::pos2(playhead, rect.bottom()),
        ],
        egui::Stroke::new(2.0, crate::theme::ui_tokens(painter.ctx()).accents.alert),
    );
    if response.hovered()
        && let Some(anchor) = response.hover_pos()
    {
        let (pans, _) =
            crate::os_input::view2d_gesture_from_ui(ui, view, anchor, egui::vec2(1.0, 0.0), false);
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if !pans && scroll != 0.0 {
            view.zoom_about(anchor, egui::vec2((1.0 + scroll * 0.002).clamp(0.5, 2.0), 1.0));
        }
    }
    // The keyboard route, drawn every frame (a row that is not laid out loses the focus).
    notify_list(ui, editor, clip, imported, pending);
    let view = &mut editor.ui.timeline_view;
    let to_time = |p: egui::Pos2| view.to_value(p).x.clamp(0.0, clip.duration.max(0.0));
    // Dragging the clip-end tab moves the clip's end: a crop, or with Alt a stretch. One drag
    // is one undo step (the edits share a merge key).
    let clip_end_id = egui::Id::new("anim-clip-end-drag");
    if response.drag_started()
        && ui
            .input(|i| i.pointer.press_origin())
            .is_some_and(|p| end_tab.expand(3.0).contains(p))
    {
        ui.data_mut(|d| d.insert_temp(clip_end_id, true));
    }
    if ui.data(|d| d.get_temp::<bool>(clip_end_id)).unwrap_or(false) {
        if response.drag_stopped() || !response.dragged() {
            ui.data_mut(|d| d.remove::<bool>(clip_end_id));
        }
        if let Some(p) = response.interact_pointer_pos() {
            let stretch = ui.input(|i| i.modifiers.alt);
            pending.push(clip_end_edit(imported, view.to_value(p).x, stretch));
        }
        return None;
    }
    // Dragging the end handle trims the preview range, not the clip.
    let end_drag_id = egui::Id::new("anim-range-end-drag");
    if response.drag_started()
        && hovered.is_none()
        && response
            .interact_pointer_pos()
            .is_some_and(|p| (p.x - re).abs() <= 6.0)
    {
        ui.data_mut(|d| d.insert_temp(end_drag_id, true));
    }
    if ui.data(|d| d.get_temp::<bool>(end_drag_id)).unwrap_or(false) {
        if response.drag_stopped() || !response.dragged() {
            ui.data_mut(|d| d.remove::<bool>(end_drag_id));
        }
        if let Some(p) = response.interact_pointer_pos() {
            editor.ui.clip_preview.drag_end(view.to_value(p).x, clip.duration);
        }
        return None;
    }
    let drag_id = egui::Id::new("anim-notify-drag");
    if response.drag_started() {
        let held = hovered.zip(hovered_grab);
        ui.data_mut(|d| d.insert_temp(drag_id, held));
        if hovered.is_some() {
            editor.ui.selected_notify = hovered;
        }
    }
    let dragging = ui
        .data(|d| d.get_temp::<Option<(usize, NotifyGrab)>>(drag_id))
        .flatten();
    if response.drag_stopped() {
        ui.data_mut(|d| d.remove::<Option<(usize, NotifyGrab)>>(drag_id));
    }
    if response.dragged()
        && let Some(p) = response.interact_pointer_pos()
    {
        let t = to_time(p);
        match dragging {
            Some((i, grab)) => {
                if let Some(n) = clip.notifies.get(i) {
                    let pointer = view.to_value(p).x;
                    let (time, duration) =
                        drag_notify_window(n.time, n.duration, grab, pointer, clip.duration, NOTIFY_STEP);
                    if n.duration.is_some() {
                        pending.push(notify_window_edit(imported, i, time, duration));
                    } else {
                        pending.push(move_notify_edit(imported, i, time));
                    }
                }
                return None;
            }
            None => return Some(t),
        }
    }
    if response.double_clicked()
        && let Some(p) = response.interact_pointer_pos()
    {
        let t = to_time(p);
        let imported = (**imported).clone();
        editor.ui.selected_notify = Some(clip.notifies.len());
        pending.push(PendingEdit::new("add notify", None, move |d| {
            clip_edits_mut(d, &imported).notifies.push(Notify {
                time: t,
                name: "Notify".into(),
                payload: None,
                duration: None,
            });
            Ok(())
        }));
        return None;
    }
    if response.clicked()
        && let Some(p) = response.interact_pointer_pos()
    {
        if hovered.is_some() {
            editor.ui.selected_notify = hovered;
            return None;
        }
        return Some(to_time(p));
    }
    None
}

/// How far Left / Right move a notify, seconds (Shift: ten times).
pub const NOTIFY_STEP: f32 = 1.0 / 30.0;

/// The clip-end tab on the timeline `rect` for a clip ending at screen x `end_x`: a small grip
/// on the top edge, apart from the full-height preview-range end line.
fn clip_end_tab(rect: egui::Rect, end_x: f32) -> egui::Rect {
    egui::Rect::from_min_max(
        egui::pos2(end_x - 5.0, rect.top()),
        egui::pos2(end_x + 5.0, rect.top() + 12.0),
    )
}

/// The pending edit of a clip-end drag to `end` seconds of the edited clip: a crop, or with
/// `stretch` a time scale ([`ClipEdits::resize_end`]). Edits of one clip share a merge key, so
/// a drag is one undo step.
pub fn clip_end_edit(imported: &AnimationClip, end: f32, stretch: bool) -> PendingEdit {
    let imported = imported.clone();
    let label = if stretch { "stretch clip" } else { "crop clip" };
    PendingEdit::new(
        label,
        Some(format!("clip-end:{}:{stretch}", imported.name)),
        move |d| {
            clip_edits_mut(d, &imported).resize_end(imported.duration, end, stretch);
            Ok(())
        },
    )
}

/// The pending edit of a notify move: the marker drag's, merge key included.
fn move_notify_edit(imported: &AnimationClip, i: usize, t: f32) -> PendingEdit {
    let imported = imported.clone();
    PendingEdit::new(
        "move notify",
        Some(format!("notify:{}:{i}", imported.name)),
        move |d| {
            let edits = clip_edits_mut(d, &imported);
            let n = edits
                .notifies
                .get_mut(i)
                .ok_or_else(|| format!("no notify {i}"))?;
            n.time = t;
            Ok(())
        },
    )
}

/// The part of a notify a timeline drag holds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NotifyGrab {
    /// The marker or the window body: the whole notify moves, `offset` seconds behind the pointer.
    Body {
        /// Pointer time minus notify time when the drag started.
        offset: f32,
    },
    /// The window's start edge: the start moves and the end stays where it is.
    Start,
    /// The window's end edge: the duration changes and the start stays where it is.
    End,
}

/// The `(time, duration)` a notify takes when `grab` is dragged to `pointer` seconds on a clip
/// of `clip_duration` seconds. A window keeps at least `min_length` seconds (one frame) and stays
/// inside `0..=clip_duration`; an instant notify (`duration` `None`) only moves.
#[must_use]
pub fn drag_notify_window(
    time: f32,
    duration: Option<f32>,
    grab: NotifyGrab,
    pointer: f32,
    clip_duration: f32,
    min_length: f32,
) -> (f32, Option<f32>) {
    let clip_end = clip_duration.max(0.0);
    let length = duration.filter(|d| d.is_finite() && *d > 0.0);
    match (grab, length) {
        (NotifyGrab::Body { offset }, None) => ((pointer - offset).clamp(0.0, clip_end), duration),
        (NotifyGrab::Body { offset }, Some(length)) => {
            let latest = (clip_end - length).max(0.0);
            ((pointer - offset).clamp(0.0, latest), Some(length))
        }
        (NotifyGrab::Start, Some(length)) => {
            let end = (time + length).min(clip_end);
            let start = pointer.clamp(0.0, (end - min_length).max(0.0));
            (start, Some((end - start).max(min_length)))
        }
        (NotifyGrab::End, Some(_)) => {
            let longest = (clip_end - time).max(min_length);
            (time, Some((pointer - time).clamp(min_length, longest)))
        }
        (NotifyGrab::Start | NotifyGrab::End, None) => (time, duration),
    }
}

/// The pending edit of a notify window drag or duration change: one merge key per notify, so a
/// drag (or keyboard steps on one notify) is one undo step.
pub fn notify_window_edit(
    imported: &AnimationClip,
    i: usize,
    time: f32,
    duration: Option<f32>,
) -> PendingEdit {
    let imported = imported.clone();
    PendingEdit::new(
        "edit notify window",
        Some(format!("notify:{}:{i}", imported.name)),
        move |d| {
            let edits = clip_edits_mut(d, &imported);
            let n = edits
                .notifies
                .get_mut(i)
                .ok_or_else(|| format!("no notify {i}"))?;
            n.time = time;
            n.duration = duration;
            Ok(())
        },
    )
}

/// The pending edit that sets the extrapolation of several clip curves at once, one undo step
/// for all of them. `targets` are `(property, name)` pairs as [`multi_curve_key`] takes them;
/// `pre` / `post` left `None` keep that side.
pub fn curve_extrapolation_edit(
    imported: &AnimationClip,
    targets: Vec<(bool, String)>,
    pre: Option<CurveExtrapolation>,
    post: Option<CurveExtrapolation>,
) -> PendingEdit {
    let imported = imported.clone();
    PendingEdit::new("set curve extrapolation", None, move |d| {
        let edits = clip_edits_mut(d, &imported);
        for (property, name) in &targets {
            let curve = if *property {
                edits
                    .property_tracks
                    .iter_mut()
                    .find(|t| &t.path == name)
                    .map(|t| &mut t.curve)
            } else {
                edits
                    .curves
                    .iter_mut()
                    .find(|c| &c.name == name)
                    .map(|c| &mut c.curve)
            }
            .ok_or_else(|| format!("no curve {name}"))?;
            if let Some(pre) = pre {
                curve.pre = pre;
            }
            if let Some(post) = post {
                curve.post = post;
            }
        }
        Ok(())
    })
}

/// The notify list under the clip timeline (FU-5, the convention of `canvas_keys`): Up / Down
/// move the focus; Enter selects the notify (its fields show below); Left / Right move it one
/// step (Shift: ten; the marker drag's edit, so presses on one notify coalesce as a drag does);
/// Delete removes it (the inspector's **Delete**); Ctrl+Shift+A adds a notify one step later (the
/// double-click's add).
fn notify_list(
    ui: &mut egui::Ui,
    editor: &mut AnimEditor,
    clip: &AnimationClip,
    imported: &std::sync::Arc<AnimationClip>,
    pending: &mut Vec<PendingEdit>,
) {
    use crate::canvas_keys::{RowKey, list_rows};
    let n = clip.notifies.len();
    let name = |i: usize| {
        clip.notifies
            .get(i)
            .map_or_else(String::new, |m| format!("Notify {} at {:.3} s", m.name, m.time))
    };
    let height = (ui.spacing().interact_size.y + ui.spacing().item_spacing.y) * n.clamp(1, 4) as f32;
    let selected = editor.ui.selected_notify.filter(|i| *i < n);
    let events = list_rows(
        ui,
        "anim-clip-notifies",
        &mut editor.ui.notify_keys,
        n,
        height,
        selected,
        &name,
    );
    for event in events {
        match event {
            RowKey::Activate(i) => editor.ui.selected_notify = Some(i),
            RowKey::Delete(i) => {
                let imported = (**imported).clone();
                editor.ui.selected_notify = None;
                pending.push(PendingEdit::new("delete notify", None, move |d| {
                    let edits = clip_edits_mut(d, &imported);
                    if i < edits.notifies.len() {
                        edits.notifies.remove(i);
                        Ok(())
                    } else {
                        Err(format!("no notify {i}"))
                    }
                }));
            }
            RowKey::Palette(i) => {
                let Some(m) = clip.notifies.get(i) else { continue };
                let t = (m.time + NOTIFY_STEP).clamp(0.0, clip.duration.max(0.0));
                let imported = (**imported).clone();
                editor.ui.selected_notify = Some(n);
                pending.push(PendingEdit::new("add notify", None, move |d| {
                    clip_edits_mut(d, &imported).notifies.push(Notify {
                        time: t,
                        name: "Notify".into(),
                        payload: None,
                        duration: None,
                    });
                    Ok(())
                }));
            }
            RowKey::Arrow { row, dx, coarse, .. } if dx != 0 => {
                let Some(m) = clip.notifies.get(row) else { continue };
                let step = NOTIFY_STEP * if coarse { 10.0 } else { 1.0 };
                let t = (m.time + dx as f32 * step).clamp(0.0, clip.duration.max(0.0));
                editor.ui.selected_notify = Some(row);
                pending.push(move_notify_edit(imported, row, t));
            }
            RowKey::Arrow { .. } | RowKey::Connect(_) => {}
        }
    }
}

fn notify_inspector(
    ui: &mut egui::Ui,
    editor: &mut AnimEditor,
    clip: &AnimationClip,
    imported: &std::sync::Arc<AnimationClip>,
    pending: &mut Vec<PendingEdit>,
) {
    ui.horizontal(|ui| {
        ui.strong(tr!("ed-anim-notifies", "Notifies"));
        ui.weak(tr!(
            "ed-anim-double-click-the-timeline-to",
            "double-click the timeline to add · drag markers to move"
        ));
    });
    let Some(i) = editor.ui.selected_notify.filter(|i| *i < clip.notifies.len()) else {
        for n in &clip.notifies {
            ui.weak(tr!(
                "ed-anim-s-3",
                "{ $time }s  { $name }",
                time = format!("{:.3}", n.time),
                name = n.name
            ));
        }
        return;
    };
    let n = clip.notifies[i].clone();
    let mut name = n.name.clone();
    let mut time = n.time;
    let mut payload = n.payload.clone().unwrap_or_default();
    // 0 s is an instant notify; a positive duration makes it a window (at least one frame).
    let mut duration = n.duration.filter(|d| d.is_finite() && *d > 0.0).unwrap_or(0.0);
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(tr!("ed-anim-name", "Name"));
        changed |= ui
            .add(crate::controls::floor_singleline(ui, &mut name).desired_width(120.0))
            .changed();
        ui.label(tr!("ed-anim-time", "Time"));
        changed |= ui
            .add(
                egui::DragValue::new(&mut time)
                    .speed(0.005)
                    .range(0.0..=clip.duration),
            )
            .changed();
        ui.label(tr!("ed-anim-notify-duration", "Duration"));
        let r = ui.add(
            egui::DragValue::new(&mut duration)
                .speed(0.005)
                .range(0.0..=(clip.duration - time).max(0.0))
                .suffix(" s"),
        );
        let r = crate::a11y_audit::name(
            r,
            egui::WidgetType::DragValue,
            &tr!(
                "ed-anim-notify-duration-name",
                "Notify window duration in seconds, 0 for an instant notify"
            ),
        );
        changed |= r.changed();
        ui.label(tr!("ed-anim-payload-ron", "Payload (RON)"));
        changed |= ui
            .add(crate::controls::floor_singleline(ui, &mut payload).desired_width(140.0))
            .changed();
        if ui.button(tr!("ed-anim-delete", "Delete")).clicked() {
            let imported = (**imported).clone();
            editor.ui.selected_notify = None;
            pending.push(PendingEdit::new("delete notify", None, move |d| {
                let edits = clip_edits_mut(d, &imported);
                if i < edits.notifies.len() {
                    edits.notifies.remove(i);
                    Ok(())
                } else {
                    Err(format!("no notify {i}"))
                }
            }));
        }
    });
    if changed {
        let imported = (**imported).clone();
        pending.push(PendingEdit::new(
            "edit notify",
            Some(format!("notify-edit:{}:{i}", imported.name)),
            move |d| {
                let edits = clip_edits_mut(d, &imported);
                let n = edits
                    .notifies
                    .get_mut(i)
                    .ok_or_else(|| format!("no notify {i}"))?;
                n.name = name;
                n.time = time;
                n.payload = (!payload.is_empty()).then_some(payload);
                n.duration = (duration > 0.0).then_some(duration.max(NOTIFY_STEP));
                Ok(())
            },
        ));
    }
}

fn curves_ui(
    ui: &mut egui::Ui,
    editor: &mut AnimEditor,
    clip: &AnimationClip,
    imported: &std::sync::Arc<AnimationClip>,
    pending: &mut Vec<PendingEdit>,
) {
    let empty = ClipEdits::default();
    let edits = editor.docs.edits.clip(&clip.name).unwrap_or(&empty);
    // Every curve and property track of the clip, in palette order (the multi-curve view, P-208).
    let all: Vec<_> = edits
        .curves
        .iter()
        .map(|c| {
            (
                false,
                c.name.as_str(),
                curve_widget::Authored {
                    curve: &c.curve,
                    handles: &c.handles,
                },
            )
        })
        .chain(edits.property_tracks.iter().map(|t| {
            (
                true,
                t.path.as_str(),
                curve_widget::Authored {
                    curve: &t.curve,
                    handles: &t.handles,
                },
            )
        }))
        .collect();
    let tokens = crate::theme::ui_tokens(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        ui.strong(tr!("ed-anim-curves", "Curves"));
        for (i, (property, name, _)) in all.iter().enumerate() {
            let key = multi_curve_key(*property, name);
            let color = super::curve_view::curve_color(&tokens, i);
            let open = editor
                .ui
                .curve
                .as_ref()
                .is_some_and(|(p, n)| p == property && n == name);
            let label = egui::RichText::new(if *property {
                tr!("ed-anim-curve-property-name", "{ $name } (property)", name = name)
            } else {
                (*name).to_owned()
            })
            .color(color);
            if ui.selectable_label(open, label).clicked() {
                editor.ui.curve = Some((*property, (*name).to_owned()));
                editor.ui.selected_key = None;
            }
            let mut visible = editor.ui.curves.visible(&key);
            let r = ui.checkbox(&mut visible, "");
            let r = crate::a11y_audit::name(
                r,
                egui::WidgetType::Checkbox,
                &tr!("ed-anim-show", "Show { $name }", name = name),
            );
            if r.on_hover_text(tr!("ed-anim-show-this-curve", "Show this curve"))
                .changed()
                && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new(("anim-curve-show", &key)))
            {
                editor.ui.curves.set_visible(&key, visible);
            }
            let mut locked = editor.ui.curves.is_locked(&key);
            let r = ui.checkbox(&mut locked, tr!("ed-anim-lock", "lock"));
            let r = crate::a11y_audit::name(
                r,
                egui::WidgetType::Checkbox,
                &tr!("ed-anim-lock-2", "Lock { $name }", name = name),
            );
            if r.changed()
                && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new(("anim-curve-lock", &key)))
            {
                editor.ui.curves.set_locked(&key, locked);
            }
            let mut solo = editor.ui.curves.is_solo(&key);
            let r = ui.checkbox(&mut solo, tr!("ed-anim-solo", "solo"));
            let r = crate::a11y_audit::name(
                r,
                egui::WidgetType::Checkbox,
                &tr!("ed-anim-solo-2", "Solo { $name }", name = name),
            );
            if r.changed()
                && crate::canvas_keys::first_in_this_frame(ui, egui::Id::new(("anim-curve-solo", &key)))
            {
                editor.ui.curves.set_solo(&key, solo);
            }
        }
        if ui
            .add_enabled(
                !all.is_empty(),
                egui::Button::new(tr!("ed-anim-frame-all", "Frame all")),
            )
            .clicked()
        {
            let points: Vec<Vec<(f32, f32)>> = all
                .iter()
                .filter(|(p, n, _)| editor.ui.curves.visible(&multi_curve_key(*p, n)))
                .map(|(_, _, c)| super::curve_view::key_points(c.curve))
                .collect();
            let b = super::curve_view::frame_all(points.iter().map(Vec::as_slice));
            editor.ui.curve_view.zoom_to_fit(b, 0.1);
        }
        if ui
            .add_enabled(
                !all.is_empty(),
                egui::Button::new(tr!("ed-anim-frame-selected", "Frame selected")),
            )
            .clicked()
        {
            let selected = editor.ui.curve.as_ref().and_then(|(property, name)| {
                let index = editor.ui.selected_key?;
                let curve = all.iter().find(|(p, n, _)| p == property && *n == name)?.2.curve;
                let key = curve.keys.get(index)?;
                Some(vec![(key.location, key.value)])
            });
            let b = if let Some(points) = selected.as_ref() {
                super::curve_view::frame_all(std::iter::once(points.as_slice()))
            } else {
                let points: Vec<Vec<(f32, f32)>> = all
                    .iter()
                    .filter(|(p, n, _)| editor.ui.curves.visible(&multi_curve_key(*p, n)))
                    .map(|(_, _, c)| super::curve_view::key_points(c.curve))
                    .collect();
                super::curve_view::frame_all(points.iter().map(Vec::as_slice))
            };
            editor.ui.curve_view.zoom_to_fit(b, 0.1);
        }
        let mut snap_time = editor.ui.curves.snap_time;
        let mut snap_value = editor.ui.curves.snap_value;
        ui.label(tr!("ed-anim-snap", "Snap"));
        if ui.add(egui::DragValue::new(&mut snap_time)).changed() {
            editor.ui.curves.snap_time = if snap_time.is_finite() && snap_time > 0.0 {
                snap_time
            } else {
                0.0
            };
        }
        if ui.add(egui::DragValue::new(&mut snap_value)).changed() {
            editor.ui.curves.snap_value = if snap_value.is_finite() && snap_value > 0.0 {
                snap_value
            } else {
                0.0
            };
        }
        let new_id = egui::Id::new("anim-new-curve");
        let mut name: String = ui.data(|d| d.get_temp(new_id)).unwrap_or_default();
        ui.add(
            crate::controls::floor_singleline(ui, &mut name)
                .hint_text(tr!("ed-anim-name-or-comp-path", "name or Comp.path"))
                .desired_width(130.0),
        );
        for (property, label) in [
            (false, tr!("ed-anim-curve-new-curve", "+ curve")),
            (true, tr!("ed-anim-curve-new-property-track", "+ property track")),
        ] {
            if ui.button(&label).clicked() && !name.is_empty() {
                let imported = (**imported).clone();
                let n = name.clone();
                let duration = clip.duration;
                editor.ui.curve = Some((property, n.clone()));
                pending.push(PendingEdit::new(format!("add {label}"), None, move |d| {
                    let curve = Curve::from(vec![
                        CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
                        CurveKey::new(duration, 1.0, CurveKeyKind::Linear),
                    ]);
                    let edits = clip_edits_mut(d, &imported);
                    if property {
                        edits.property_tracks.retain(|t| t.path != n);
                        edits.property_tracks.push(EditPropertyTrack {
                            path: n,
                            curve,
                            handles: Vec::new(),
                        });
                    } else {
                        edits.curves.retain(|c| c.name != n);
                        edits.curves.push(EditCurve {
                            name: n,
                            curve,
                            handles: Vec::new(),
                        });
                    }
                    Ok(())
                }));
            }
        }
        ui.data_mut(|d| d.insert_temp(new_id, name));
    });
    let Some((property, name)) = editor.ui.curve.clone() else {
        ui.weak(tr!(
            "ed-anim-add-or-pick-a-curve",
            "Add or pick a curve to edit it."
        ));
        return;
    };
    let Some((_, _, authored)) = all.iter().find(|(p, n, _)| *p == property && *n == name) else {
        return;
    };
    let curve = authored.curve;
    ui.horizontal(|ui| {
        ui.weak(tr!("ed-anim-keys-value-at-playhead-double", "{ $name }: { $len } keys · value at playhead { $n } · double-click adds · right-click a key for its menu", name = name, len = curve.keys.len(), n = format!("{:.3}", regia_animation::curve_tangents::value_at_authored(curve, authored.handles, editor.ui.scrub))));
        if ui.add(crate::controls::floor_button(ui, tr!("ed-anim-delete-curve", "Delete curve"))).clicked() {
            let imported = (**imported).clone();
            let n = name.clone();
            editor.ui.curve = None;
            pending.push(PendingEdit::new("delete curve", None, move |d| {
                let edits = clip_edits_mut(d, &imported);
                edits.curves.retain(|c| property || c.name != n);
                edits.property_tracks.retain(|t| !property || t.path != n);
                Ok(())
            }));
        }
    });
    // Extrapolation before the first key and after the last: the pick applies to the open curve
    // and every other shown, unlocked curve, as one undo step.
    ui.horizontal(|ui| {
        let mut picked = (None, None);
        for before in [true, false] {
            let current = if before { curve.pre } else { curve.post };
            let salt = ("anim-curve-extrap", &clip.name, property, &name, before);
            if let Some(mode) = curve_widget::extrapolation_picker(ui, salt, before, current) {
                if before {
                    picked.0 = Some(mode);
                } else {
                    picked.1 = Some(mode);
                }
            }
        }
        if picked != (None, None) {
            let open = multi_curve_key(property, &name);
            let targets = all
                .iter()
                .filter(|(p, n, _)| {
                    let key = multi_curve_key(*p, n);
                    key == open || (editor.ui.curves.visible(&key) && !editor.ui.curves.is_locked(&key))
                })
                .map(|(p, n, _)| (*p, (*n).to_owned()))
                .collect();
            pending.push(curve_extrapolation_edit(imported, targets, picked.0, picked.1));
        }
    });
    let id = egui::Id::new(("anim-curve", &clip.name, property, &name));
    let key = multi_curve_key(property, &name);
    let others: Vec<_> = all
        .iter()
        .enumerate()
        .filter_map(|(i, (p, n, c))| {
            let other = multi_curve_key(*p, n);
            if other == key || !editor.ui.curves.visible(&other) {
                return None;
            }
            Some(curve_widget::Background {
                source: c,
                color: curve_widget::curve_color(&tokens, i),
                locked: editor.ui.curves.is_locked(&other),
            })
        })
        .collect();
    let output = curve_widget::show(
        ui,
        id,
        authored,
        &mut editor.ui.curve_view,
        &mut editor.ui.selected_key,
        curve_widget::Options {
            playhead: Some(editor.ui.scrub),
            background: &others,
            list: curve_widget::KeyList::Animation,
            color: tokens.accents.select,
            display: Some(&mut editor.ui.curves.display),
            cleanup: true,
        },
    );
    let action = editor.ui.curves.filter(&key, output.action.and_then(action_of));
    match action {
        Some(CurveAction::Scrub(t)) => editor.ui.scrub = t.clamp(0.0, clip.duration.max(0.0)),
        Some(action) => {
            let snapped = snap_action(
                action.clone(),
                editor.ui.curves.snap_time,
                editor.ui.curves.snap_value,
            );
            let mut after = curve.clone();
            let mut handles_after = authored.handles.to_vec();
            let (selected, report) = match apply_authored(&mut after, &mut handles_after, &snapped) {
                Ok(out) => out,
                Err(err) => {
                    editor.toast = err;
                    return;
                }
            };
            if let (CurveAction::Cleanup { tool, span }, Some(report)) = (&action, report) {
                curve_widget::record_cleanup(ui.ctx(), id, *tool, *span, report);
            }
            if after == *curve && handles_after.as_slice() == authored.handles {
                return;
            }
            editor.ui.selected_key = selected;
            let imported = (**imported).clone();
            let merge = output
                .gesture
                .map(|gesture| format!("curve:{}:{key}:{gesture}", clip.name));
            let label = match &action {
                CurveAction::Cleanup { .. } => "clean up curve",
                CurveAction::Retime(_) => "retime keys",
                CurveAction::EulerFilter(_) => "euler filter",
                _ => "edit curve",
            };
            pending.push(PendingEdit::new(label, merge, move |d| {
                let edits = clip_edits_mut(d, &imported);
                if property {
                    let track = edits
                        .property_tracks
                        .iter_mut()
                        .find(|t| t.path == name)
                        .ok_or_else(|| format!("no curve {name}"))?;
                    track.curve = after;
                    track.handles = handles_after;
                } else {
                    let edit = edits
                        .curves
                        .iter_mut()
                        .find(|c| c.name == name)
                        .ok_or_else(|| format!("no curve {name}"))?;
                    edit.curve = after;
                    edit.handles = handles_after;
                }
                Ok(())
            }));
        }
        None => {}
    }
}

/// The multi-curve key of a clip curve (`curve:<name>`) or property track (`property:<path>`).
#[must_use]
pub fn multi_curve_key(property: bool, name: &str) -> String {
    if property {
        format!("property:{name}")
    } else {
        format!("curve:{name}")
    }
}

fn root_motion_plot(ui: &mut egui::Ui, clip: &AnimationClip, scrub: f32) {
    let mode = clip.root_motion.as_ref().map(|r| r.mode);
    ui.strong(tr!("ed-anim-root-motion", "Root motion"));
    let Some(mode) = mode.filter(|m| *m != RootMotionMode::None) else {
        ui.weak(tr!(
            "ed-anim-none-the-clip-plays-in",
            "none (the clip plays in place)"
        ));
        return;
    };
    let path = root_trajectory(clip, 60);
    let travelled = path_length(&path);
    ui.monospace(tr!(
        "ed-anim-m-travelled-over-s-m",
        "{ $mode }: { $travelled } m travelled over { $duration } s ({ $n } m/s)",
        mode = format!("{:?}", mode),
        travelled = format!("{:.2}", travelled),
        duration = format!("{:.2}", clip.duration),
        n = format!("{:.2}", travelled / clip.duration.max(1e-3))
    ));
    let size = egui::vec2(ui.available_width(), ui.available_height().max(60.0));
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, egui::Color32::from_gray(26));
    let extent = path
        .iter()
        .map(|p| p.x.abs().max(p.z.abs()))
        .fold(0.1f32, f32::max)
        * 1.15;
    let mut view = View2d {
        rect,
        ..View2d::default()
    };
    view.zoom_to_fit([-extent, -extent, extent, extent], 0.0);
    let s = view.scale.x.min(view.scale.y);
    view.scale = egui::vec2(s, s);
    // Top-down: x right, z up the plot.
    let to = |p: Vec3| view.to_screen(egui::vec2(p.x, p.z));
    painter.add(egui::Shape::line(
        path.iter().map(|p| to(*p)).collect(),
        egui::Stroke::new(2.0, egui::Color32::from_rgb(120, 200, 140)),
    ));
    painter.circle_filled(to(Vec3::ZERO), 3.0, egui::Color32::WHITE);
    let at = (scrub / clip.duration.max(1e-3) * (path.len().saturating_sub(1)) as f32).round() as usize;
    if let Some(p) = path.get(at) {
        painter.circle_filled(to(*p), 4.0, crate::theme::ui_tokens(painter.ctx()).accents.alert);
    }
}

/// A root motion mode's label in the editor's language; `XZ` and `XYZ` name axes and stay as they are.
fn root_motion_label(mode: RootMotionMode) -> String {
    match mode {
        RootMotionMode::None => tr!("ed-anim-root-motion-none", "None"),
        RootMotionMode::XZ => "XZ".to_owned(),   // l10n: verbatim
        RootMotionMode::XYZ => "XYZ".to_owned(), // l10n: verbatim
        RootMotionMode::Yaw => tr!("ed-anim-root-motion-yaw", "Yaw"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_length_counts_out_and_back_travel() {
        let path = [Vec3::ZERO, Vec3::new(2.0, 0.0, 0.0), Vec3::ZERO];
        assert!((path_length(&path) - 4.0).abs() < 1e-6);
        assert_eq!(path_length(&[]), 0.0);
        assert_eq!(path_length(&[Vec3::X]), 0.0);
    }

    #[test]
    fn trajectory_and_first_edit_keep_imported_notifies() {
        let rig = PreviewRig::demo();
        let walk = rig.clip("Walk").expect("walk").clone();
        let path = root_trajectory(&walk, 10);
        assert_eq!(path.len(), 11);
        assert!((path[10].z - 1.4).abs() < 1e-3, "{:?}", path[10]);
        let mut docs = AnimDocs::default();
        clip_edits_mut(&mut docs, &walk).notifies.push(Notify {
            time: 0.5,
            name: "Extra".into(),
            payload: None,
            duration: None,
        });
        assert_eq!(
            docs.edits.clip("Walk").map(|c| c.notifies.len()),
            Some(3),
            "2 imported + 1"
        );
    }

    /// FU-5: the notify list selects a notify (Enter), moves it one step (Right: the marker
    /// drag's edit) and deletes the other (Delete: the inspector's) with keys only; the clip edits
    /// equal the ones the mouse's drag and Delete build.
    #[test]
    fn the_notify_list_edits_by_keyboard_what_the_mouse_edits() {
        use crate::canvas_keys::test_input::{frame, key, labels_of, tab_to};
        use egui::{Key, Modifiers};
        const SIZE: [f32; 2] = [1100.0, 900.0];
        let rig = PreviewRig::demo();
        let walk = rig.clip("Walk").expect("walk").clone();
        assert_eq!(walk.notifies.len(), 2, "the demo clip's notifies");
        let world_of = || {
            let mut world = World::new();
            world.init_resource::<crate::command::UndoStack>();
            let mut editor = AnimEditor::default();
            editor.ui.clip = Some("Walk".into());
            world.insert_resource(editor);
            world
        };
        let mut mouse = world_of();
        let t = (walk.notifies[1].time + NOTIFY_STEP).clamp(0.0, walk.duration);
        apply_pending(&mut mouse, vec![move_notify_edit(&walk, 1, t)]);
        let w = walk.clone();
        apply_pending(
            &mut mouse,
            vec![PendingEdit::new("delete notify", None, move |d| {
                clip_edits_mut(d, &w).notifies.remove(0);
                Ok(())
            })],
        );

        let mut world = world_of();
        let ctx = egui::Context::default();
        let first = frame(&ctx, SIZE, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        assert!(
            labels_of(&first, egui::accesskit::Role::Canvas)
                .contains(&"Clip timeline canvas, 2 notifies".to_string()),
            "{:?}",
            labels_of(&first, egui::accesskit::Role::Canvas)
        );
        let second = format!(
            "Notify {} at {:.3} s",
            walk.notifies[1].name, walk.notifies[1].time
        );
        tab_to(&ctx, SIZE, &second, false, 400, |ui| {
            anim_clip_panel(ui, &mut world, None)
        });
        frame(&ctx, SIZE, vec![key(Key::Enter, Modifiers::NONE)], |ui| {
            anim_clip_panel(ui, &mut world, None)
        });
        assert_eq!(
            world.resource::<AnimEditor>().ui.selected_notify,
            Some(1),
            "Enter selects"
        );
        frame(&ctx, SIZE, vec![key(Key::ArrowRight, Modifiers::NONE)], |ui| {
            anim_clip_panel(ui, &mut world, None)
        });
        frame(&ctx, SIZE, vec![key(Key::ArrowUp, Modifiers::NONE)], |ui| {
            anim_clip_panel(ui, &mut world, None)
        });
        frame(&ctx, SIZE, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        frame(&ctx, SIZE, vec![key(Key::Delete, Modifiers::NONE)], |ui| {
            anim_clip_panel(ui, &mut world, None)
        });
        assert_eq!(
            format!("{:?}", world.resource::<AnimEditor>().docs.edits),
            format!("{:?}", mouse.resource::<AnimEditor>().docs.edits)
        );
    }

    /// One pointer drag across the clip timeline's top edge from `from` to `to` seconds,
    /// holding `modifiers`.
    fn drag_timeline_top(
        ctx: &egui::Context,
        world: &mut World,
        from: f32,
        to: f32,
        modifiers: egui::Modifiers,
    ) {
        use crate::canvas_keys::test_input::frame;
        use egui::{Event, PointerButton};
        const SIZE: [f32; 2] = [1100.0, 900.0];
        let at = |world: &World, t: f32| {
            let view = &world.resource::<AnimEditor>().ui.timeline_view;
            egui::pos2(view.to_screen(egui::vec2(t, 0.0)).x, view.rect.top() + 6.0)
        };
        let (a, b) = (at(world, from), at(world, to));
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers,
        };
        for events in [
            vec![Event::ModifiersChanged(modifiers), Event::PointerMoved(a)],
            vec![button(a, true)],
            vec![Event::PointerMoved(a + (b - a) * 0.5)],
            vec![Event::PointerMoved(b)],
            vec![button(b, false)],
            vec![Event::ModifiersChanged(egui::Modifiers::NONE)],
        ] {
            frame(ctx, SIZE, events, |ui| anim_clip_panel(ui, world, None));
        }
    }

    /// P-213: dragging the clip-end tab crops the clip (plain) or stretches it (Alt); each drag
    /// is one undo step, and the preview range is not what moves.
    #[test]
    fn dragging_the_clip_end_tab_crops_and_alt_drag_stretches_the_clip() {
        use crate::canvas_keys::test_input::frame;
        const SIZE: [f32; 2] = [1100.0, 900.0];
        let walk = PreviewRig::demo().clip("Walk").expect("walk").clone();
        let mut world = World::new();
        world.init_resource::<crate::command::UndoStack>();
        let mut editor = AnimEditor::default();
        editor.ui.clip = Some("Walk".into());
        world.insert_resource(editor);
        let ctx = egui::Context::default();
        for _ in 0..3 {
            frame(&ctx, SIZE, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        }
        let edits = |world: &World| {
            world
                .resource::<AnimEditor>()
                .docs
                .edits
                .clip("Walk")
                .cloned()
                .unwrap_or_default()
        };
        let d = walk.duration;
        drag_timeline_top(&ctx, &mut world, d, d * 0.5, egui::Modifiers::NONE);
        let cropped = edits(&world);
        let crop = cropped.trim_end.expect("the drag cropped the clip");
        assert!((crop - d * 0.5).abs() < d * 0.02, "crop {crop} of {d}");
        assert_eq!(cropped.time_scale, None, "a plain drag does not stretch");
        assert_eq!(
            world.resource::<AnimEditor>().ui.clip_preview.range,
            None,
            "the clip end moved, not the preview range"
        );
        // The edited clip now ends at the crop: Alt-drag its end out to the old length.
        frame(&ctx, SIZE, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        drag_timeline_top(&ctx, &mut world, crop, d, egui::Modifiers::ALT);
        let stretched = edits(&world);
        assert_eq!(stretched.trim_end, Some(crop), "a stretch keeps the crop");
        let scale = stretched.effective_time_scale();
        assert!((scale * crop - d).abs() < d * 0.02, "scale {scale}");
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_descriptions(),
            vec!["Anim: stretch clip".to_string(), "Anim: crop clip".to_string()],
            "one undo step per drag"
        );
    }

    fn panel_world() -> World {
        let mut world = World::new();
        world.init_resource::<AnimEditor>();
        world.init_resource::<crate::command::UndoStack>();
        let mut editor = world.resource_mut::<AnimEditor>();
        let editor = &mut *editor;
        let walk = editor.rig_or_demo().clip("Walk").expect("walk").clone();
        editor.ui.clip = Some("Walk".into());
        let edits = clip_edits_mut(&mut editor.docs, &walk);
        for (name, v) in [("Lean", 1.0), ("Bob", -1.0)] {
            edits.curves.push(EditCurve {
                name: name.into(),
                curve: Curve::from(vec![
                    CurveKey::new(0.0, 0.0, CurveKeyKind::Linear),
                    CurveKey::new(1.0, v, CurveKeyKind::Linear),
                ]),
                handles: Vec::new(),
            });
        }
        editor.ui.curve = Some((false, "Lean".into()));
        world
    }

    #[test]
    fn curve_widget_clip_key_presses_undo_one_at_a_time() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        use egui::{Key, Modifiers};

        let mut world = panel_world();
        let ctx = egui::Context::default();
        let size = [1400.0, 900.0];
        let location = |world: &World| {
            world
                .resource::<AnimEditor>()
                .docs
                .edits
                .clip("Walk")
                .expect("clip edits")
                .curves[0]
                .curve
                .keys[1]
                .location
        };
        frame(&ctx, size, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        tab_to(
            &ctx,
            size,
            "Key 2 of 2: 1.00 s, value 1.00, linear",
            false,
            100,
            |ui| anim_clip_panel(ui, &mut world, None),
        );
        let step = super::super::curve_view::KEY_TIME_STEP;
        for _ in 0..2 {
            frame(&ctx, size, vec![key(Key::ArrowRight, Modifiers::NONE)], |ui| {
                anim_clip_panel(ui, &mut world, None);
            });
        }
        assert!((location(&world) - (1.0 + 2.0 * step)).abs() < 1e-5);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 2);
        for time in [1.0 + step, 1.0] {
            assert!(crate::command::undo_world(&mut world));
            assert!((location(&world) - time).abs() < 1e-5);
        }
    }

    #[test]
    fn curve_widget_clip_drag_follows_a_key_past_its_neighbor() {
        use crate::canvas_keys::test_input::frame;
        use egui::{Event, Modifiers, PointerButton};

        let mut world = panel_world();
        let ctx = egui::Context::default();
        let size = [1400.0, 900.0];
        let draw = |world: &mut World, events| {
            frame(&ctx, size, events, |ui| anim_clip_panel(ui, world, None));
        };
        let keys = |world: &World| {
            world
                .resource::<AnimEditor>()
                .docs
                .edits
                .clip("Walk")
                .expect("clip edits")
                .curves[0]
                .curve
                .keys
                .clone()
        };
        let before = keys(&world);
        draw(&mut world, vec![]);
        let view = world.resource::<AnimEditor>().ui.curve_view;
        let from = view.to_screen(egui::vec2(0.0, 0.0));
        let to = |t, v| view.to_screen(egui::vec2(t, v));
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        draw(&mut world, vec![Event::PointerMoved(from)]);
        draw(&mut world, vec![button(from, true)]);
        for at in [to(0.5, 0.25), to(1.05, 0.5), to(0.75, 0.25)] {
            draw(&mut world, vec![Event::PointerMoved(at)]);
        }
        draw(&mut world, vec![button(to(0.75, 0.25), false)]);

        let actual = keys(&world);
        assert!((actual[0].location - 0.75).abs() < 0.01, "{actual:?}");
        assert!((actual[0].value - 0.25).abs() < 0.01, "{actual:?}");
        assert_eq!(actual[1], before[1]);
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 1);
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(keys(&world), before);
    }

    /// P-207, P-208, P-211, P-213, P-216 keyboard path: every new clip-panel control is reached by
    /// Tab and works from the keyboard (speed slider, preview range end, onion skins, a curve's
    /// visibility and lock, the clip search).
    #[test]
    fn the_new_clip_panel_controls_work_from_the_keyboard() {
        use crate::canvas_keys::test_input::{frame, key, tab_to, text};
        let ctx = egui::Context::default();
        let size = [1400.0, 900.0];
        let mut world = panel_world();
        let none = egui::Modifiers::NONE;
        frame(&ctx, size, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        let update = frame(&ctx, size, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        let names: Vec<String> = crate::a11y_audit::widget_names(&update)
            .into_iter()
            .map(|(_, n)| n)
            .collect();
        for want in [
            "Preview speed",
            "Preview range end",
            "Show Bob",
            "Lock Lean",
            "Clip",
        ] {
            assert!(names.iter().any(|n| n == want), "{want} not in {names:?}");
        }
        let speed = world.resource::<AnimEditor>().ui.clip_preview.speed;
        tab_to(&ctx, size, "Preview speed", false, 80, |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        frame(&ctx, size, vec![key(egui::Key::ArrowRight, none)], |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        assert!(world.resource::<AnimEditor>().ui.clip_preview.speed > speed);
        tab_to(&ctx, size, "Preview range end", false, 80, |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        frame(&ctx, size, vec![key(egui::Key::ArrowDown, none)], |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        assert!(
            world.resource::<AnimEditor>().ui.clip_preview.range.is_some(),
            "the end moved: the preview range is trimmed"
        );
        for name in ["Onion skins", "Show Bob", "Lock Lean"] {
            tab_to(&ctx, size, name, false, 80, |ui| {
                anim_clip_panel(ui, &mut world, None)
            });
            frame(&ctx, size, vec![key(egui::Key::Space, none)], |ui| {
                anim_clip_panel(ui, &mut world, None);
            });
            frame(&ctx, size, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        }
        {
            let ui = &world.resource::<AnimEditor>().ui;
            assert!(ui.clip_preview.onion.enabled);
            assert!(!ui.curves.visible("curve:Bob"));
            assert!(ui.curves.is_locked("curve:Lean"));
        }
        // The clip picker: open it from the keyboard, Tab into the search, type.
        tab_to(&ctx, size, "Clip", true, 80, |ui| {
            anim_clip_panel(ui, &mut world, None)
        });
        frame(&ctx, size, vec![key(egui::Key::Enter, none)], |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        frame(&ctx, size, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        tab_to(&ctx, size, "Search clips", false, 10, |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        frame(&ctx, size, vec![text("ru")], |ui| {
            anim_clip_panel(ui, &mut world, None)
        });
        assert_eq!(world.resource::<AnimEditor>().ui.clip_list.filter, "ru");
    }

    #[test]
    fn curve_cleanup_rewrites_range_after_remove_redundant_and_bake() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        use egui::{Event, Key, Modifiers, PointerButton};

        let mut world = panel_world();
        world
            .resource_mut::<AnimEditor>()
            .docs
            .edits
            .clip_mut("Walk")
            .curves[0]
            .curve = Curve::from(
            [
                (0.0, 0.0),
                (1.0, 1.0),
                (2.0, 2.0),
                (3.0, 3.0),
                (4.0, 10.0),
                (5.0, 0.0),
            ]
            .into_iter()
            .map(|(t, v)| CurveKey::new(t, v, CurveKeyKind::Linear))
            .collect::<Vec<_>>(),
        );
        let ctx = egui::Context::default();
        let size = [1400.0, 900.0];
        let draw = |world: &mut World, events| {
            frame(&ctx, size, events, |ui| anim_clip_panel(ui, world, None));
        };
        let keys = |world: &World| {
            world
                .resource::<AnimEditor>()
                .docs
                .edits
                .clip("Walk")
                .expect("clip edits")
                .curves[0]
                .curve
                .keys
                .clone()
        };
        let click = |world: &mut World, pos, modifiers: Modifiers| {
            draw(
                world,
                vec![Event::ModifiersChanged(modifiers), Event::PointerMoved(pos)],
            );
            draw(
                world,
                vec![Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers,
                }],
            );
            draw(
                world,
                vec![Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers,
                }],
            );
            draw(world, vec![Event::ModifiersChanged(Modifiers::NONE)]);
        };

        // Initial layout so the canvas fits and knows key screen positions.
        draw(&mut world, vec![]);
        let view = world.resource::<AnimEditor>().ui.curve_view;
        let k1 = view.to_screen(egui::vec2(1.0, 1.0));
        let k3 = view.to_screen(egui::vec2(3.0, 3.0));
        // Pick range 1..=3 with click + Shift+click.
        click(&mut world, k1, Modifiers::NONE);
        click(&mut world, k3, Modifiers::SHIFT);
        let widget_id = egui::Id::new(("anim-curve", "Walk", false, "Lean"));
        assert_eq!(
            ctx.data(|d| d.get_temp::<(usize, usize)>(widget_id.with("span"))),
            Some((1, 3))
        );

        let click_cleanup_tool = |world: &mut World, label: &str| {
            draw(world, vec![key(Key::Escape, Modifiers::NONE)]);
            draw(world, vec![]);
            tab_to(&ctx, size, "Clean up", false, 120, |ui| {
                anim_clip_panel(ui, world, None);
            });
            draw(world, vec![key(Key::Enter, Modifiers::NONE)]);
            draw(world, vec![]);
            tab_to(&ctx, size, label, false, 60, |ui| {
                anim_clip_panel(ui, world, None);
            });
            draw(world, vec![key(Key::Enter, Modifiers::NONE)]);
            draw(world, vec![]);
        };

        // Remove redundant deletes key 2, shrinking span 1..=3 to 1..=2.
        click_cleanup_tool(&mut world, "Remove redundant keys");
        let after_remove = keys(&world);
        assert_eq!(after_remove.len(), 5, "{after_remove:?}");
        assert_eq!(
            ctx.data(|d| d.get_temp::<(usize, usize)>(widget_id.with("span"))),
            Some((1, 2)),
            "span must track the post-edit range"
        );
        assert_eq!(world.resource::<AnimEditor>().ui.selected_key, Some(1));

        // A second tool on the same selection must not touch key 3 (old key 4, outside 1..=3).
        click_cleanup_tool(&mut world, "Smooth");
        let after_smooth = keys(&world);
        assert_eq!(
            after_smooth, after_remove,
            "smooth on rewritten span 1..=2 must not edit key 2 or old key 4"
        );

        // Bake on 1..=2 (1.0..=3.0 s at 30 Hz = 61 keys) grows the stored span to 1..=61.
        click_cleanup_tool(&mut world, "Bake");
        let after_bake = keys(&world);
        assert_eq!(after_bake.len(), 64, "3 outside + 61 baked keys");
        assert_eq!(
            ctx.data(|d| d.get_temp::<(usize, usize)>(widget_id.with("span"))),
            Some((1, 61)),
            "span must grow to cover the baked keys"
        );
        assert_eq!(world.resource::<AnimEditor>().ui.selected_key, Some(1));
    }

    /// ANI-06: dragging a notify window's end changes only its duration, dragging its start keeps
    /// its end where it was, the body moves the whole window; the window keeps at least one frame
    /// and stays inside the clip; an instant notify only moves.
    #[test]
    fn notify_window_drags_keep_their_edges_and_one_frame() {
        let frame = NOTIFY_STEP;
        let near = |a: (f32, Option<f32>), b: (f32, f32)| {
            let d = a.1.expect("a window");
            assert!(
                (a.0 - b.0).abs() < 1e-5 && (d - b.1).abs() < 1e-5,
                "{a:?} vs {b:?}"
            );
        };
        // End handle: start stays, duration follows the pointer, at least one frame, clamped.
        near(
            drag_notify_window(0.2, Some(0.3), NotifyGrab::End, 0.7, 1.0, frame),
            (0.2, 0.5),
        );
        near(
            drag_notify_window(0.2, Some(0.3), NotifyGrab::End, 0.1, 1.0, frame),
            (0.2, frame),
        );
        near(
            drag_notify_window(0.2, Some(0.3), NotifyGrab::End, 4.0, 1.0, frame),
            (0.2, 0.8),
        );
        // Start handle: the end (0.5) stays fixed.
        near(
            drag_notify_window(0.2, Some(0.3), NotifyGrab::Start, 0.1, 1.0, frame),
            (0.1, 0.4),
        );
        near(
            drag_notify_window(0.2, Some(0.3), NotifyGrab::Start, 0.45, 1.0, frame),
            (0.45, 0.05),
        );
        near(
            drag_notify_window(0.2, Some(0.3), NotifyGrab::Start, 0.9, 1.0, frame),
            (0.5 - frame, frame),
        );
        near(
            drag_notify_window(0.2, Some(0.3), NotifyGrab::Start, -1.0, 1.0, frame),
            (0.0, 0.5),
        );
        // Body: the duration is kept and the window stays inside the clip.
        let body = NotifyGrab::Body { offset: 0.1 };
        near(
            drag_notify_window(0.2, Some(0.3), body, 0.5, 1.0, frame),
            (0.4, 0.3),
        );
        near(
            drag_notify_window(0.2, Some(0.3), body, 2.0, 1.0, frame),
            (0.7, 0.3),
        );
        near(
            drag_notify_window(0.2, Some(0.3), body, -2.0, 1.0, frame),
            (0.0, 0.3),
        );
        // An instant notify only moves; its edges do not exist.
        assert_eq!(drag_notify_window(0.2, None, body, 0.5, 1.0, frame), (0.4, None));
        assert_eq!(
            drag_notify_window(0.2, None, NotifyGrab::End, 0.9, 1.0, frame),
            (0.2, None)
        );
    }

    /// ANI-06: one window drag is one undo step (its edits share a merge key), and undo restores
    /// the instant notify it started from.
    #[test]
    fn a_notify_window_drag_is_one_undo_step() {
        let rig = PreviewRig::demo();
        let walk = rig.clip("Walk").expect("walk").clone();
        let mut world = World::new();
        world.init_resource::<crate::command::UndoStack>();
        let mut editor = AnimEditor::default();
        editor.ui.clip = Some("Walk".into());
        world.insert_resource(editor);
        let start = walk.notifies[0].time;
        for end in [0.1, 0.15, 0.2] {
            apply_pending(&mut world, vec![notify_window_edit(&walk, 0, start, Some(end))]);
        }
        let notify = |world: &World| {
            world
                .resource::<AnimEditor>()
                .docs
                .edits
                .clip("Walk")
                .map(|e| e.notifies[0].clone())
        };
        assert_eq!(notify(&world).and_then(|n| n.duration), Some(0.2));
        assert_eq!(world.resource::<crate::command::UndoStack>().undo_depth(), 1);
        assert!(crate::command::undo_world(&mut world));
        assert_eq!(notify(&world).and_then(|n| n.duration), None);
    }

    /// ANI-02: picking ping-pong before the first key sets it on both shown curves as one undo
    /// step; undo puts both back; the extrapolated stretch of a curve picks nothing.
    #[test]
    fn extrapolation_picks_on_two_curves_undo_together_and_never_pick() {
        let rig = PreviewRig::demo();
        let walk = rig.clip("Walk").expect("walk").clone();
        let mut world = World::new();
        world.init_resource::<crate::command::UndoStack>();
        let mut editor = AnimEditor::default();
        editor.ui.clip = Some("Walk".into());
        world.insert_resource(editor);
        let ramp = Curve::from(vec![
            CurveKey::new(1.0, 0.0, CurveKeyKind::Linear),
            CurveKey::new(2.0, 1.0, CurveKeyKind::Linear),
        ]);
        let (a, b) = (ramp.clone(), ramp.clone());
        let w = walk.clone();
        apply_pending(
            &mut world,
            vec![PendingEdit::new("add curves", None, move |d| {
                let edits = clip_edits_mut(d, &w);
                edits.curves.push(EditCurve {
                    name: "a".into(),
                    curve: a,
                    handles: Vec::new(),
                });
                edits.curves.push(EditCurve {
                    name: "b".into(),
                    curve: b,
                    handles: Vec::new(),
                });
                Ok(())
            })],
        );
        let depth = world.resource::<crate::command::UndoStack>().undo_depth();
        let targets = vec![(false, "a".to_owned()), (false, "b".to_owned())];
        apply_pending(
            &mut world,
            vec![curve_extrapolation_edit(
                &walk,
                targets,
                Some(CurveExtrapolation::PingPong),
                None,
            )],
        );
        let modes = |world: &World| {
            let edits = world.resource::<AnimEditor>().docs.edits.clip("Walk").cloned();
            edits
                .map(|e| {
                    e.curves
                        .iter()
                        .map(|c| (c.curve.pre, c.curve.post))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        };
        let ping = (CurveExtrapolation::PingPong, CurveExtrapolation::Hold);
        assert_eq!(modes(&world), vec![ping, ping]);
        assert_eq!(
            world.resource::<crate::command::UndoStack>().undo_depth(),
            depth + 1
        );
        // Ping-pong mirrors the keyed span: 0.5 s before the first key reads 0.5.
        let edited = world.resource::<AnimEditor>().docs.edits.clip("Walk").cloned();
        let curve = edited.map(|e| e.curves[0].curve.clone()).expect("curve a");
        assert!((curve.value_at(0.5) - 0.5).abs() < 1e-5);
        // The dimmed extrapolated line is not a key or a handle: a pick on it finds nothing.
        let mut view = View2d {
            rect: egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 200.0)),
            ..View2d::default()
        };
        view.zoom_to_fit([0.0, -0.5, 3.0, 1.5], 0.0);
        let on_line = view.to_screen(egui::vec2(0.5, curve.value_at(0.5)));
        assert_eq!(super::super::curve_view::pick(&curve, &view, on_line), None);
        assert!(crate::command::undo_world(&mut world));
        let hold = (CurveExtrapolation::Hold, CurveExtrapolation::Hold);
        assert_eq!(modes(&world), vec![hold, hold]);
    }

    /// The names of `clip`'s authored notifies with their times, in stored order.
    fn notify_rows(world: &World, clip: &str) -> Vec<(String, f32)> {
        let editor = world.resource::<AnimEditor>();
        let edits = editor.docs.edits.clip(clip).expect("edits");
        edits.notifies.iter().map(|n| (n.name.clone(), n.time)).collect()
    }

    fn walk_world() -> (World, std::sync::Arc<AnimationClip>) {
        let mut world = World::new();
        world.init_resource::<crate::command::UndoStack>();
        let mut editor = AnimEditor::default();
        editor.ui.clip = Some("Walk".into());
        world.insert_resource(editor);
        (world, PreviewRig::demo().clip("Walk").expect("walk").clone())
    }

    /// Deleting the notify a row names removes that notify, also when it was added after later ones.
    #[test]
    fn deleting_a_listed_notify_removes_the_one_it_names() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        use egui::{Key, Modifiers};
        const SIZE: [f32; 2] = [1100.0, 900.0];
        let (mut world, walk) = walk_world();
        let w = walk.clone();
        apply_pending(
            &mut world,
            vec![PendingEdit::new("add notify", None, move |d| {
                clip_edits_mut(d, &w).notifies.push(Notify {
                    time: 0.05,
                    name: "Early".into(),
                    payload: None,
                    duration: None,
                });
                Ok(())
            })],
        );
        let ctx = egui::Context::default();
        tab_to(&ctx, SIZE, "Notify Early at 0.050 s", false, 400, |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        frame(&ctx, SIZE, vec![key(Key::Delete, Modifiers::NONE)], |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        let names: Vec<String> = notify_rows(&world, "Walk").into_iter().map(|(n, _)| n).collect();
        let kept: Vec<String> = walk.notifies.iter().map(|n| n.name.clone()).collect();
        assert_eq!(names, kept);
    }

    /// Moving a notify past its neighbour keeps the same notify selected and moving.
    #[test]
    fn moving_a_notify_past_another_keeps_moving_the_same_one() {
        use crate::canvas_keys::test_input::{frame, key, tab_to};
        use egui::{Key, Modifiers};
        const SIZE: [f32; 2] = [1100.0, 900.0];
        let (mut world, walk) = walk_world();
        let first = format!(
            "Notify {} at {:.3} s",
            walk.notifies[0].name, walk.notifies[0].time
        );
        let ctx = egui::Context::default();
        tab_to(&ctx, SIZE, &first, false, 400, |ui| {
            anim_clip_panel(ui, &mut world, None);
        });
        for arrow in [Key::ArrowRight, Key::ArrowRight, Key::ArrowLeft] {
            frame(&ctx, SIZE, vec![key(arrow, Modifiers::SHIFT)], |ui| {
                anim_clip_panel(ui, &mut world, None);
            });
            frame(&ctx, SIZE, vec![], |ui| anim_clip_panel(ui, &mut world, None));
        }
        let rows = notify_rows(&world, "Walk");
        let time = |name: &str| {
            rows.iter()
                .find(|(n, _)| n == name)
                .map(|(_, t)| *t)
                .expect("notify")
        };
        let want = walk.notifies[0].time + NOTIFY_STEP * 10.0;
        assert!((time(&walk.notifies[0].name) - want).abs() < 1e-4, "{rows:?}");
        assert!(
            (time(&walk.notifies[1].name) - walk.notifies[1].time).abs() < 1e-6,
            "{rows:?}"
        );
    }

    /// A cooked clip can carry any duration: the panel holds the times it derives from it at zero.
    #[test]
    fn a_clip_without_a_usable_length_can_be_scrubbed() {
        use crate::canvas_keys::test_input::{bounds_of, frame, key, tab_to};
        use egui::accesskit::Role;
        use egui::{Event, Key, Modifiers, PointerButton};
        const SIZE: [f32; 2] = [1100.0, 900.0];
        for duration in [-1.0, f32::NAN] {
            let (mut world, walk) = walk_world();
            {
                let mut editor = world.resource_mut::<AnimEditor>();
                let mut rig = PreviewRig::demo();
                let mut broken = (*walk).clone();
                broken.duration = duration;
                for clip in &mut rig.clips {
                    if clip.name == "Walk" {
                        *clip = std::sync::Arc::new(broken.clone());
                    }
                }
                editor.rig = Some(rig);
            }
            let ctx = egui::Context::default();
            let label = format!(
                "Notify {} at {:.3} s",
                walk.notifies[0].name, walk.notifies[0].time
            );
            tab_to(&ctx, SIZE, &label, false, 400, |ui| {
                anim_clip_panel(ui, &mut world, None);
            });
            let update = frame(&ctx, SIZE, vec![], |ui| anim_clip_panel(ui, &mut world, None));
            let row = bounds_of(&update, Role::Button, &label)
                .or_else(|| bounds_of(&update, Role::ListBoxOption, &label))
                .expect("notify row");
            frame(&ctx, SIZE, vec![key(Key::ArrowRight, Modifiers::NONE)], |ui| {
                anim_clip_panel(ui, &mut world, None)
            });
            // The timeline canvas is drawn above its keyboard list.
            for up in [40.0, 70.0, 100.0] {
                let pos = egui::pos2(row.center().x + 200.0, row.top() - up);
                for event in [
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::NONE,
                    },
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: false,
                        modifiers: Modifiers::NONE,
                    },
                ] {
                    frame(&ctx, SIZE, vec![event], |ui| {
                        anim_clip_panel(ui, &mut world, None);
                    });
                }
            }
            assert_eq!(world.resource::<AnimEditor>().ui.scrub, 0.0, "{duration}");
        }
    }
}
