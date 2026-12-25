// SPDX-License-Identifier: MPL-2.0
//! Grade section of the post-volume inspector (ADR-15276).
//!
//! Curves, wheels and the local-tone amounts write the volume's `overrides` through one
//! [`SetProperty`] on `overrides`, so a drag is one undo step.
//! [`GradeSplit`] is editor UI state: it is not a scene field and it is not undone.

use regia_ecs::prelude::*;
use regia_render::post_volumes::{blend_post_volumes, gather_contributions};
use regia_render::{
    GradeCurve, PhotographicGrade, PostOverrides, PostSettings, PostVolume, RenderProfile,
    enforce_curve_knots, gate_local_tone, sample_curve,
};
use regia_scene::GlobalTransform;

use crate::command::{SetProperty, apply_and_push};

/// Before/after split of the editor viewport. The left half drops the photographic grade and
/// keeps lift, gamma, gain and white balance. Not saved with the level.
#[derive(Resource, Default, Clone, Copy)]
pub struct GradeSplit {
    /// Draw the ungraded and graded halves side by side.
    pub enabled: bool,
}

/// Draws the Grade section for one post volume.
pub(crate) fn section(ui: &mut egui::Ui, world: &mut World, entity: Entity, component: &str) {
    ui.separator();
    ui.heading(tr!("ed-inspector-grade-section", "Grade"));
    let mut split = world.get_resource::<GradeSplit>().copied().unwrap_or_default();
    if ui
        .checkbox(
            &mut split.enabled,
            tr!("ed-inspector-grade-split-compare", "Split compare"),
        )
        .changed()
    {
        world.insert_resource(split);
    }
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-shadows", "Shadows"),
        -100.0,
        100.0,
        0.0,
        |o| o.curve_shadows,
        |o, v| o.curve_shadows = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-darks", "Darks"),
        -100.0,
        100.0,
        0.0,
        |o| o.curve_darks,
        |o, v| o.curve_darks = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-lights", "Lights"),
        -100.0,
        100.0,
        0.0,
        |o| o.curve_lights,
        |o, v| o.curve_lights = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-highlights", "Highlights"),
        -100.0,
        100.0,
        0.0,
        |o| o.curve_highlights,
        |o, v| o.curve_highlights = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-split-shadows", "Split shadows"),
        0.0,
        100.0,
        25.0,
        |o| o.split_shadows,
        |o, v| o.split_shadows = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-split-darks", "Split darks"),
        0.0,
        100.0,
        50.0,
        |o| o.split_darks,
        |o, v| o.split_darks = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-split-lights", "Split lights"),
        0.0,
        100.0,
        75.0,
        |o| o.split_lights,
        |o, v| o.split_lights = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-whites", "Whites"),
        -100.0,
        100.0,
        0.0,
        |o| o.whites,
        |o, v| o.whites = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-blacks", "Blacks"),
        -100.0,
        100.0,
        0.0,
        |o| o.blacks,
        |o, v| o.blacks = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-vibrance", "Vibrance"),
        -100.0,
        100.0,
        0.0,
        |o| o.vibrance,
        |o, v| o.vibrance = v,
    );
    if let Some(overrides) = live(world, entity) {
        parametric_plot(ui, &overrides);
    }
    curve_editor(
        ui,
        world,
        entity,
        component,
        GradeCurve::Master,
        tr!("ed-inspector-grade-master", "Master"),
    );
    curve_editor(
        ui,
        world,
        entity,
        component,
        GradeCurve::Red,
        tr!("ed-inspector-grade-red", "Red"),
    );
    curve_editor(
        ui,
        world,
        entity,
        component,
        GradeCurve::Green,
        tr!("ed-inspector-grade-green", "Green"),
    );
    curve_editor(
        ui,
        world,
        entity,
        component,
        GradeCurve::Blue,
        tr!("ed-inspector-grade-blue", "Blue"),
    );
    ui.collapsing(tr!("ed-inspector-grade-mixer", "Mixer"), |ui| {
        for index in 0..8 {
            mixer_band(ui, world, entity, component, index);
        }
    });
    wheel_row(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-wheel-shadows", "Shadow wheel"),
        |o| o.wheel_shadows,
        |o, v| o.wheel_shadows = v,
    );
    wheel_row(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-wheel-midtones", "Midtone wheel"),
        |o| o.wheel_midtones,
        |o, v| o.wheel_midtones = v,
    );
    wheel_row(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-wheel-highlights", "Highlight wheel"),
        |o| o.wheel_highlights,
        |o, v| o.wheel_highlights = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-blending", "Blending"),
        0.0,
        100.0,
        50.0,
        |o| o.wheel_blending,
        |o, v| o.wheel_blending = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-balance", "Balance"),
        -100.0,
        100.0,
        0.0,
        |o| o.wheel_balance,
        |o, v| o.wheel_balance = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-local-highlights", "Local highlights"),
        -100.0,
        100.0,
        0.0,
        |o| o.local_highlights,
        |o, v| o.local_highlights = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-local-shadows", "Local shadows"),
        -100.0,
        100.0,
        0.0,
        |o| o.local_shadows,
        |o, v| o.local_shadows = v,
    );
    amount(
        ui,
        world,
        entity,
        component,
        tr!("ed-inspector-grade-clarity", "Clarity"),
        -100.0,
        100.0,
        0.0,
        |o| o.clarity,
        |o, v| o.clarity = v,
    );
    local_tone_row(ui, world, entity, component);
}

/// Copies the blended photographic grade at `eye` onto `post` and leaves every other post
/// field alone, then applies [`gate_local_tone`].
pub(crate) fn copy_volume_photo(
    world: &mut World,
    eye: [f32; 3],
    post: &mut PostSettings,
    profile: &RenderProfile,
) {
    let mut query = world.query::<(Entity, &PostVolume, &GlobalTransform)>();
    let mut contributions = Vec::new();
    gather_contributions(query.iter(world), eye, &mut contributions);
    let mut blended = post.clone();
    blend_post_volumes(&mut blended, &mut contributions);
    post.grade.photo = blended.grade.photo;
    gate_local_tone(post, profile);
}

/// When [`GradeSplit`] is on and the frame has one full view, replaces that view with a left
/// half at the default photographic grade and a right half that keeps it. An existing split
/// (several window views) is left as it is.
pub(crate) fn apply_grade_split(
    world: &World,
    extracted: &mut regia_render::ExtractedFrame,
    split: &mut Vec<[f32; 4]>,
) {
    let enabled = world
        .get_resource::<GradeSplit>()
        .is_some_and(|grade| grade.enabled);
    if !enabled || extracted.views.len() != 1 || !split.is_empty() {
        return;
    }
    let mut left = extracted.views[0].clone();
    let mut right = extracted.views[0].clone();
    left.post.grade.photo = PhotographicGrade::default();
    left.viewport = [0.0, 0.0, 0.5, 1.0];
    right.viewport = [0.5, 0.0, 0.5, 1.0];
    extracted.views = vec![left, right];
    *split = vec![[0.0, 0.0, 0.5, 1.0], [0.5, 0.0, 0.5, 1.0]];
}

fn live(world: &World, entity: Entity) -> Option<PostOverrides> {
    world.get::<PostVolume>(entity).map(|volume| volume.overrides)
}

fn write_overrides(world: &mut World, entity: Entity, component: &str, overrides: PostOverrides) {
    match SetProperty::capture(world, entity, component, "overrides", Box::new(overrides)) {
        Ok(command) => apply_and_push(world, command),
        Err(err) => tracing::warn!(target: "regia_editor", "grade override: {err}"),
    }
}

#[allow(clippy::too_many_arguments)]
fn amount(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    component: &str,
    label: String,
    lo: f32,
    hi: f32,
    fallback: f32,
    get: impl Fn(&PostOverrides) -> Option<f32>,
    set: impl Fn(&mut PostOverrides, Option<f32>),
) {
    let Some(mut overrides) = live(world, entity) else {
        return;
    };
    let mut value = get(&overrides).unwrap_or(fallback);
    if ui
        .add(egui::Slider::new(&mut value, lo..=hi).text(label))
        .changed()
    {
        set(&mut overrides, Some(value));
        write_overrides(world, entity, component, overrides);
    }
}

fn photo_of(overrides: &PostOverrides) -> PhotographicGrade {
    let mut photo = PhotographicGrade::default();
    let put = |slot: &mut f32, value: Option<f32>| {
        if let Some(value) = value {
            *slot = value;
        }
    };
    put(&mut photo.curve_shadows, overrides.curve_shadows);
    put(&mut photo.curve_darks, overrides.curve_darks);
    put(&mut photo.curve_lights, overrides.curve_lights);
    put(&mut photo.curve_highlights, overrides.curve_highlights);
    put(&mut photo.split_shadows, overrides.split_shadows);
    put(&mut photo.split_darks, overrides.split_darks);
    put(&mut photo.split_lights, overrides.split_lights);
    if let Some(knots) = overrides.curve_master {
        photo.curve_master = knots;
    }
    if let Some(knots) = overrides.curve_red {
        photo.curve_red = knots;
    }
    if let Some(knots) = overrides.curve_green {
        photo.curve_green = knots;
    }
    if let Some(knots) = overrides.curve_blue {
        photo.curve_blue = knots;
    }
    photo
}

fn knots_of(overrides: &PostOverrides, curve: GradeCurve) -> [f32; 8] {
    let stored = match curve {
        GradeCurve::Master => overrides.curve_master,
        GradeCurve::Red => overrides.curve_red,
        GradeCurve::Green => overrides.curve_green,
        GradeCurve::Blue => overrides.curve_blue,
        GradeCurve::Parametric => None,
    };
    let mut knots = stored.unwrap_or_else(identity_knots);
    enforce_curve_knots(&mut knots);
    knots
}

fn identity_knots() -> [f32; 8] {
    let mut knots = [0.0; 8];
    for (index, knot) in knots.iter_mut().enumerate() {
        *knot = index as f32 / 7.0;
    }
    knots
}

fn store_knots(overrides: &mut PostOverrides, curve: GradeCurve, knots: [f32; 8]) {
    match curve {
        GradeCurve::Master => overrides.curve_master = Some(knots),
        GradeCurve::Red => overrides.curve_red = Some(knots),
        GradeCurve::Green => overrides.curve_green = Some(knots),
        GradeCurve::Blue => overrides.curve_blue = Some(knots),
        GradeCurve::Parametric => {}
    }
}

fn parametric_plot(ui: &mut egui::Ui, overrides: &PostOverrides) {
    let photo = photo_of(overrides);
    let (response, painter) = ui.allocate_painter(egui::vec2(220.0, 110.0), egui::Sense::hover());
    draw_curve(&painter, response.rect, &photo, GradeCurve::Parametric, None);
}

fn curve_editor(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    component: &str,
    curve: GradeCurve,
    label: String,
) {
    ui.label(label.as_str());
    let Some(overrides) = live(world, entity) else {
        return;
    };
    let mut knots = knots_of(&overrides, curve);
    let photo = {
        let mut photo = photo_of(&overrides);
        match curve {
            GradeCurve::Master => photo.curve_master = knots,
            GradeCurve::Red => photo.curve_red = knots,
            GradeCurve::Green => photo.curve_green = knots,
            GradeCurve::Blue => photo.curve_blue = knots,
            GradeCurve::Parametric => {}
        }
        photo
    };
    let (response, painter) = ui.allocate_painter(egui::vec2(220.0, 120.0), egui::Sense::click_and_drag());
    draw_curve(&painter, response.rect, &photo, curve, Some(&knots));
    crate::canvas_keys::name_canvas(
        ui.ctx(),
        response.id,
        &tr!(
            "ed-inspector-grade-curve-canvas",
            "{ $curve } curve, 8 knots",
            curve = label.as_str()
        ),
    );
    // The knot list is the canvas's keyboard route: one focusable row per knot, so the curve is
    // edited and read out without the pointer.
    let keys_id = response.id.with("grade-knot-keys");
    let mut keys = ui
        .data(|d| d.get_temp::<crate::canvas_keys::ListKeys>(keys_id))
        .unwrap_or_default();
    if let Some(row) = keys.focused().filter(|row| *row < knots.len()) {
        let centre = plot_pos(response.rect, row as f32 / 7.0, knots[row]);
        crate::canvas_keys::focus_ring(
            &painter,
            egui::Rect::from_center_size(centre, egui::vec2(7.0, 7.0)),
        );
    }
    let mut changed = false;
    if (response.dragged() || response.clicked())
        && let Some(pos) = response.interact_pointer_pos()
    {
        let rect = response.rect;
        let x = ((pos.x - rect.left()) / rect.width().max(1.0)).clamp(0.0, 1.0);
        let y = (1.0 - (pos.y - rect.top()) / rect.height().max(1.0)).clamp(0.0, 1.0);
        let index = (x * 7.0).round() as usize;
        if let Some(knot) = knots.get_mut(index.min(7)) {
            *knot = y;
        }
        enforce_curve_knots(&mut knots);
        changed = true;
    }
    ui.weak(tr!(
        "ed-inspector-grade-knot-keys",
        "Alt+Up / Down: raise or lower the knot · Shift: coarse · Delete: reset"
    ));
    let shown = knots;
    let events = crate::canvas_keys::list_rows(
        ui,
        ("grade-knots", component, format!("{curve:?}")),
        &mut keys,
        shown.len(),
        crate::canvas_keys::LIST_HEIGHT,
        None,
        &|row| {
            tr!(
                "ed-inspector-grade-knot",
                "Knot { $index }: in { $input }, out { $output }",
                index = row + 1,
                input = format!("{:.2}", row as f32 / 7.0),
                output = format!("{:.2}", shown[row])
            )
        },
    );
    ui.data_mut(|d| d.insert_temp(keys_id, keys));
    changed |= apply_knot_keys(&mut knots, &events);
    if changed {
        let mut next = overrides;
        store_knots(&mut next, curve, knots);
        write_overrides(world, entity, component, next);
    }
}

/// Fine and coarse (Shift) steps of an Alt+Up / Down knot nudge, in curve output units.
const KNOT_STEP: f32 = 0.01;
const KNOT_STEP_COARSE: f32 = 0.05;

/// Applies the knot list's keys: Alt+Up / Down raises or lowers the focused knot, Delete puts it
/// back on the identity line. Knots stay non-decreasing in 0..1 ([`enforce_curve_knots`]).
/// Returns whether a knot changed.
fn apply_knot_keys(knots: &mut [f32; 8], events: &[crate::canvas_keys::RowKey]) -> bool {
    use crate::canvas_keys::RowKey;
    let before = *knots;
    for event in events {
        match *event {
            RowKey::Arrow {
                row,
                dy,
                alt: true,
                coarse,
                ..
            } if dy != 0 => {
                let step = if coarse { KNOT_STEP_COARSE } else { KNOT_STEP };
                if let Some(knot) = knots.get_mut(row) {
                    // Screen down (+1) lowers the output.
                    *knot = (*knot - dy as f32 * step).clamp(0.0, 1.0);
                }
            }
            RowKey::Delete(row) => {
                if let Some(knot) = knots.get_mut(row) {
                    *knot = row as f32 / 7.0;
                }
            }
            _ => {}
        }
    }
    enforce_curve_knots(knots);
    *knots != before
}

fn draw_curve(
    painter: &egui::Painter,
    rect: egui::Rect,
    photo: &PhotographicGrade,
    curve: GradeCurve,
    knots: Option<&[f32; 8]>,
) {
    painter.rect_filled(rect, 2.0, egui::Color32::from_rgb(24, 24, 28));
    let mut points = Vec::with_capacity(64);
    for step in 0..64 {
        let x = step as f32 / 63.0;
        let y = sample_curve(photo, curve, x);
        points.push(plot_pos(rect, x, y));
    }
    painter.add(egui::Shape::line(
        points,
        egui::Stroke::new(1.5, egui::Color32::from_rgb(220, 220, 230)),
    ));
    if let Some(knots) = knots {
        for (index, knot) in knots.iter().enumerate() {
            let pos = plot_pos(rect, index as f32 / 7.0, *knot);
            painter.circle_filled(pos, 3.5, egui::Color32::from_rgb(240, 180, 60));
        }
    }
}

fn plot_pos(rect: egui::Rect, x: f32, y: f32) -> egui::Pos2 {
    egui::pos2(
        rect.left() + x.clamp(0.0, 1.0) * rect.width(),
        rect.bottom() - y.clamp(0.0, 1.0) * rect.height(),
    )
}

fn mixer_band(ui: &mut egui::Ui, world: &mut World, entity: Entity, component: &str, index: usize) {
    let label = match index {
        0 => tr!("ed-inspector-grade-band-red", "Red"),
        1 => tr!("ed-inspector-grade-band-orange", "Orange"),
        2 => tr!("ed-inspector-grade-band-yellow", "Yellow"),
        3 => tr!("ed-inspector-grade-band-green", "Green"),
        4 => tr!("ed-inspector-grade-band-aqua", "Aqua"),
        5 => tr!("ed-inspector-grade-band-blue", "Blue"),
        6 => tr!("ed-inspector-grade-band-purple", "Purple"),
        _ => tr!("ed-inspector-grade-band-magenta", "Magenta"),
    };
    ui.label(label);
    band_slider(
        ui,
        world,
        entity,
        component,
        index,
        |o| &mut o.mixer_hue,
        tr!("ed-inspector-grade-hue", "Hue"),
    );
    band_slider(
        ui,
        world,
        entity,
        component,
        index,
        |o| &mut o.mixer_sat,
        tr!("ed-inspector-grade-sat", "Saturation"),
    );
    band_slider(
        ui,
        world,
        entity,
        component,
        index,
        |o| &mut o.mixer_lum,
        tr!("ed-inspector-grade-lum", "Luminance"),
    );
}

fn band_slider(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    component: &str,
    index: usize,
    row: impl Fn(&mut PostOverrides) -> &mut Option<[f32; 8]>,
    label: String,
) {
    let Some(mut overrides) = live(world, entity) else {
        return;
    };
    let mut value = row(&mut overrides).unwrap_or([0.0; 8])[index];
    if ui
        .add(egui::Slider::new(&mut value, -100.0..=100.0).text(label))
        .changed()
    {
        let slot = row(&mut overrides);
        let mut bands = slot.unwrap_or([0.0; 8]);
        bands[index] = value;
        *slot = Some(bands);
        write_overrides(world, entity, component, overrides);
    }
}

fn wheel_row(
    ui: &mut egui::Ui,
    world: &mut World,
    entity: Entity,
    component: &str,
    label: String,
    get: impl Fn(&PostOverrides) -> Option<[f32; 3]>,
    set: impl Fn(&mut PostOverrides, Option<[f32; 3]>),
) {
    ui.label(label);
    let Some(overrides) = live(world, entity) else {
        return;
    };
    let mut wheel = get(&overrides).unwrap_or([0.0, 0.0, 0.0]);
    // Volume blending and the agent store hue in 0..360; the slider uses the same range so
    // egui's in-place clamp never rewrites a stored hue when another wheel slider moves.
    wheel[0] = if wheel[0].is_finite() {
        wheel[0].rem_euclid(360.0)
    } else {
        0.0
    };
    let mut changed = false;
    changed |= ui
        .add(egui::Slider::new(&mut wheel[0], 0.0..=360.0).text(tr!("ed-inspector-grade-wheel-hue", "Hue")))
        .changed();
    changed |= ui
        .add(
            egui::Slider::new(&mut wheel[1], 0.0..=100.0)
                .text(tr!("ed-inspector-grade-wheel-sat", "Saturation")),
        )
        .changed();
    changed |= ui
        .add(
            egui::Slider::new(&mut wheel[2], -100.0..=100.0)
                .text(tr!("ed-inspector-grade-wheel-lum", "Luminance")),
        )
        .changed();
    if changed {
        let Some(mut next) = live(world, entity) else {
            return;
        };
        set(&mut next, Some(wheel));
        write_overrides(world, entity, component, next);
    }
}

fn local_tone_row(ui: &mut egui::Ui, world: &mut World, entity: Entity, component: &str) {
    let Some(overrides) = live(world, entity) else {
        return;
    };
    let current = overrides.local_tone;
    ui.label(tr!("ed-inspector-grade-local-tone", "Local tone"));
    ui.horizontal(|ui| {
        let follow = ui.selectable_label(
            current.is_none(),
            tr!("ed-inspector-grade-follow-tier", "Follow tier"),
        );
        let on = ui.selectable_label(current == Some(true), tr!("ed-inspector-grade-on", "On"));
        let off = ui.selectable_label(current == Some(false), tr!("ed-inspector-grade-off", "Off"));
        let next = if follow.clicked() {
            Some(None)
        } else if on.clicked() {
            Some(Some(true))
        } else if off.clicked() {
            Some(Some(false))
        } else {
            None
        };
        if let Some(value) = next {
            let Some(mut overrides) = live(world, entity) else {
                return;
            };
            overrides.local_tone = value;
            write_overrides(world, entity, component, overrides);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_render::{PostVolumeShape, RenderProfilePreset};

    use crate::canvas_keys::RowKey;

    fn alt(row: usize, dy: i32, coarse: bool) -> RowKey {
        RowKey::Arrow {
            row,
            dx: 0,
            dy,
            alt: true,
            coarse,
        }
    }

    #[test]
    fn knot_keys_raise_lower_and_reset_a_knot() {
        let mut knots = identity_knots();
        assert!(apply_knot_keys(&mut knots, &[alt(3, -1, false)]));
        assert!((knots[3] - (3.0 / 7.0 + KNOT_STEP)).abs() < 1.0e-6);
        assert!(apply_knot_keys(&mut knots, &[alt(3, 1, true)]));
        assert!((knots[3] - (3.0 / 7.0 + KNOT_STEP - KNOT_STEP_COARSE)).abs() < 1.0e-6);
        assert!(apply_knot_keys(&mut knots, &[RowKey::Delete(3)]));
        assert_eq!(knots, identity_knots());
    }

    #[test]
    fn knot_keys_keep_the_curve_monotone_and_ignore_plain_arrows() {
        let mut knots = identity_knots();
        let plain = RowKey::Arrow {
            row: 2,
            dx: 0,
            dy: 1,
            alt: false,
            coarse: false,
        };
        assert!(!apply_knot_keys(&mut knots, &[plain, RowKey::Activate(2)]));
        assert!(apply_knot_keys(&mut knots, &[alt(0, -1, true); 40]));
        assert!(knots.windows(2).all(|pair| pair[0] <= pair[1]));
        assert!(knots.iter().all(|knot| (0.0..=1.0).contains(knot)));
        assert!((knots[7] - 1.0).abs() < 1.0e-6);
    }

    #[test]
    fn editor_view_copies_the_photo_and_leaves_saturation() {
        let mut world = World::new();
        world.spawn((
            PostVolume {
                shape: PostVolumeShape::Unbound,
                overrides: PostOverrides {
                    vibrance: Some(40.0),
                    saturation: Some(2.0),
                    ..PostOverrides::default()
                },
                ..PostVolume::default()
            },
            GlobalTransform::IDENTITY,
        ));
        let mut post = PostSettings::default();
        let saturation = post.saturation;
        let profile = RenderProfile::from_preset(RenderProfilePreset::DesktopHigh);
        copy_volume_photo(&mut world, [0.0, 0.0, 0.0], &mut post, &profile);
        assert!((post.grade.photo.vibrance - 40.0).abs() < 1.0e-3);
        assert_eq!(post.saturation, saturation);
    }
}
