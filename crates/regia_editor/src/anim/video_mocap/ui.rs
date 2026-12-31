// SPDX-License-Identifier: MPL-2.0
//! The "Import video capture" window: what to import, and the video, the detected points and the
//! result side by side at one time.

use regia_asset_pipeline::video_mocap::PersonChoice;
use regia_asset_pipeline::video_mocap::source::{LINKS, PersonKeypoints};
use regia_ecs::prelude::*;
use regia_render::RenderDevice;

use super::super::preview::{orbit_state, save_orbit, skinned_widget};
use super::super::preview_mesh::{self, MeshSource, View};
use super::super::retarget_panel::gate_toggle;
use super::{Finished, ImportForm, PointSource, VideoMocap};
use crate::data_panels::PanelError;
use crate::theme::ThemeTokens;
use crate::video_panel::{self, VideoPanel};
use regia_animation::RetargetSolver;

/// A forward move of at most this many frames decodes on from the shown one instead of seeking.
const MAX_STEP_FRAMES: u64 = 8;

/// What the window shows besides the form: the playhead and the open video.
#[derive(Default)]
pub(super) struct ViewState {
    /// Playhead, seconds from the video's start.
    time: f64,
    playing: bool,
    /// The last UI frame that ran the side effects: egui may lay a window out twice per frame.
    frame: Option<u64>,
    /// The video beside the points, and the path it was opened with.
    picture: Option<(String, VideoPanel)>,
    picture_error: Option<PanelError>,
}

/// What the window asked for.
#[derive(Default)]
struct Request {
    /// `Some(write)`: start an import, writing the clips or only previewing them.
    start: Option<bool>,
    cancel: bool,
    /// A click on the points: the person at this time and pixel.
    pick: Option<PersonChoice>,
}

/// Draws the window when it is open. The shell calls it once per layout pass, whatever panel is
/// focused.
pub fn show_window(ctx: &egui::Context, world: &mut World) {
    if !world.get_resource::<VideoMocap>().is_some_and(|state| state.open) {
        return;
    }
    let _span = tracing::trace_span!("video_mocap_window").entered();
    let Some(mut state) = world.remove_resource::<VideoMocap>() else {
        return;
    };
    let frame = ctx.cumulative_frame_nr();
    let first_pass = state.view.frame != Some(frame);
    state.view.frame = Some(frame);
    if first_pass {
        follow(ctx, world, &mut state);
    }
    world.insert_resource(state);
    let device = world.get_resource::<RenderDevice>().cloned();
    let tokens = crate::theme::ui_tokens(ctx);
    let mut open = true;
    let mut request = Request::default();
    egui::Window::new(tr!("ed-anim-mocap-title", "Import video capture"))
        .id(egui::Id::new("video-mocap-window"))
        .open(&mut open)
        .resizable(true)
        // Tall enough to show the report under the three views; egui limits it to the screen.
        .default_size([860.0, 760.0])
        .show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("video-mocap-scroll")
                .show(ui, |ui| {
                    {
                        let mut state = world.resource_mut::<VideoMocap>();
                        form_ui(ui, &mut state.form, first_pass);
                        run_ui(ui, &state, &tokens, &mut request);
                    }
                    let finished = world.resource::<VideoMocap>().finished.clone();
                    if let Some(finished) = finished {
                        result_ui(
                            ui,
                            world,
                            &finished,
                            device.as_ref(),
                            &tokens,
                            (first_pass, &mut request),
                        );
                    }
                });
        });
    world.resource_mut::<VideoMocap>().open = open;
    if first_pass {
        apply(world, &request);
    }
}

fn apply(world: &mut World, request: &Request) {
    if let Some(person) = request.pick {
        world.resource_mut::<VideoMocap>().form.person = person;
    }
    if request.cancel {
        super::cancel(world);
    }
    if let Some(write) = request.start {
        let form = world.resource::<VideoMocap>().form.clone();
        if let Err(error) = super::start(world, &form, write) {
            world.resource_mut::<VideoMocap>().error = Some(error);
        }
    }
}

/// Moves the playhead and brings the picture to it, once per UI frame.
fn follow(ctx: &egui::Context, world: &mut World, state: &mut VideoMocap) {
    let Some(finished) = &state.finished else {
        return;
    };
    let view = &mut state.view;
    if view.playing {
        view.time += f64::from(ctx.input(|i| i.stable_dt));
        if view.time > finished.duration() {
            view.time = 0.0;
        }
        ctx.request_repaint();
    }
    view.time = view.time.min(finished.duration());
    let wanted = finished.form.video.trim();
    if view.picture.as_ref().map_or("", |(path, _)| path.as_str()) != wanted {
        view.picture = None;
        view.picture_error = None;
        if !wanted.is_empty() {
            let mut panel = VideoPanel::default();
            view.picture_error = open_picture(world, &mut panel, wanted).err();
            view.picture = Some((wanted.to_owned(), panel));
        }
    }
    let Some((_, panel)) = view.picture.as_mut().filter(|(_, panel)| panel.is_open()) else {
        return;
    };
    let rate = panel.summary().and_then(|summary| summary.fps).unwrap_or(30.0);
    let frame = (view.time * rate).round().max(0.0) as u64;
    let frame = panel
        .total_frames()
        .map_or(frame, |total| frame.min(total.saturating_sub(1)));
    let shown = panel.frame_index();
    let moved = match shown {
        Some(shown) if shown == frame => return,
        Some(shown) if frame > shown && frame - shown <= MAX_STEP_FRAMES => {
            panel.step((frame - shown) as i64).map(drop)
        }
        _ => panel.seek_frame(frame).map(drop),
    };
    if let Err(error) = moved {
        view.picture_error = Some(error);
    }
}

/// Opens the video for display. The import itself also takes absolute paths under the project; the
/// player takes project paths only.
fn open_picture(world: &mut World, panel: &mut VideoPanel, path: &str) -> Result<(), PanelError> {
    let root = crate::agent_ext::agent_root(world);
    let relative = std::path::Path::new(path)
        .strip_prefix(&root)
        .ok()
        .and_then(|rest| rest.to_str())
        .unwrap_or(path)
        .replace('\\', "/");
    let settings = video_panel::settings_of(world);
    let others = video_panel::others(world);
    panel.open(&root, &relative, &settings, others)
}

fn text_field(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) {
    ui.label(label);
    let response = ui.add(
        egui::TextEdit::singleline(value)
            .desired_width(280.0)
            .min_size(egui::vec2(0.0, 24.0))
            .hint_text(hint),
    );
    crate::a11y_audit::name(response, egui::WidgetType::TextEdit, label);
    ui.end_row();
}

fn number_field(
    ui: &mut egui::Ui,
    label: &str,
    value: &mut f64,
    (range, speed, suffix): (std::ops::RangeInclusive<f64>, f64, &str),
) {
    ui.label(label);
    let response = ui.add(
        egui::DragValue::new(value)
            .range(range)
            .speed(speed)
            .suffix(suffix),
    );
    crate::a11y_audit::named_drag_value(response, label, *value);
    ui.end_row();
}

fn form_ui(ui: &mut egui::Ui, form: &mut ImportForm, first_pass: bool) {
    ui.label(tr!(
        "ed-anim-mocap-local",
        "Everything runs on this computer. The video and the points are not uploaded anywhere."
    ));
    ui.horizontal_wrapped(|ui| {
        ui.label(tr!("ed-anim-mocap-points-from", "Points from"));
        for (source, label) in [
            (PointSource::File, tr!("ed-anim-mocap-from-file", "Keypoint file")),
            (
                PointSource::Detector,
                tr!("ed-anim-mocap-from-video", "Detector on the video"),
            ),
            (
                PointSource::Sample,
                tr!("ed-anim-mocap-from-sample", "Sample walk"),
            ),
        ] {
            ui.selectable_value(&mut form.source, source, label);
        }
    });
    egui::Grid::new("video-mocap-form").num_columns(2).show(ui, |ui| {
        if form.source == PointSource::File {
            text_field(
                ui,
                &tr!("ed-anim-mocap-keypoints", "Keypoint file"),
                &mut form.keypoints,
                "capture/walk.keypoints.json",
            );
        }
        if form.source != PointSource::Sample {
            text_field(
                ui,
                &tr!("ed-anim-mocap-video", "Video"),
                &mut form.video,
                "capture/walk.webm",
            );
        }
        if form.source == PointSource::Detector {
            text_field(
                ui,
                &tr!("ed-anim-mocap-network", "Detector"),
                &mut form.network,
                "movenet-singlepose-lightning",
            );
            text_field(
                ui,
                &tr!("ed-anim-mocap-weights", "Detector weights"),
                &mut form.weights,
                "capture/detector.onnx",
            );
        }
        text_field(
            ui,
            &tr!("ed-anim-mocap-character", "Character"),
            &mut form.character,
            "demo",
        );
        number_field(
            ui,
            &tr!("ed-anim-mocap-height", "Performer's height"),
            &mut form.height,
            (0.5..=2.6, 0.01, " m"),
        );
        text_field(
            ui,
            &tr!("ed-anim-mocap-name", "Clip name"),
            &mut form.name,
            &form_name_hint(form.source),
        );
        text_field(
            ui,
            &tr!("ed-anim-mocap-out-dir", "Output folder"),
            &mut form.out_dir,
            "assets/clips",
        );
    });
    egui::CollapsingHeader::new(tr!("ed-anim-mocap-settings", "Settings"))
        .id_salt("video-mocap-settings")
        .show(ui, |ui| settings_ui(ui, form, first_pass));
}

fn form_name_hint(source: PointSource) -> String {
    match source {
        PointSource::Sample => "sample_walk".into(),
        PointSource::File | PointSource::Detector => {
            tr!("ed-anim-mocap-name-hint", "the input file's name")
        }
    }
}

fn settings_ui(ui: &mut egui::Ui, form: &mut ImportForm, first_pass: bool) {
    egui::Grid::new("video-mocap-settings-grid")
        .num_columns(2)
        .show(ui, |ui| {
            ui.label(tr!("ed-anim-mocap-person", "Person"));
            ui.horizontal(|ui| person_ui(ui, &mut form.person));
            ui.end_row();
            number_field(
                ui,
                &tr!("ed-anim-mocap-confidence", "Lowest confidence"),
                &mut form.min_confidence,
                (0.01..=0.99, 0.01, ""),
            );
            number_field(
                ui,
                &tr!("ed-anim-mocap-gap", "Longest gap to fill"),
                &mut form.max_gap,
                (0.0..=2.0, 0.01, " s"),
            );
            number_field(
                ui,
                &tr!("ed-anim-mocap-smooth", "Smoothing cut-off"),
                &mut form.smooth_hz,
                (0.5..=30.0, 0.1, " Hz"),
            );
            text_field(
                ui,
                &tr!("ed-anim-mocap-lifter", "Lifting network weights"),
                &mut form.lifter_weights,
                &tr!("ed-anim-mocap-lifter-hint", "empty: geometric lifter"),
            );
            text_field(
                ui,
                &tr!("ed-anim-mocap-manifest", "Weights manifest"),
                &mut form.weights_manifest,
                &tr!("ed-anim-mocap-manifest-hint", "empty: the engine's"),
            );
            ui.label(tr!("ed-anim-mocap-solver", "Retarget solver"));
            ui.horizontal(|ui| {
                ui.selectable_value(
                    &mut form.solver,
                    RetargetSolver::WholeBody,
                    tr!("ed-anim-mocap-whole-body", "Whole body"),
                );
                ui.selectable_value(
                    &mut form.solver,
                    RetargetSolver::Transfer,
                    tr!("ed-anim-mocap-transfer", "Transfer"),
                );
            });
            ui.end_row();
        });
    let before = form.foot_plant;
    ui.checkbox(
        &mut form.foot_plant,
        tr!("ed-anim-mocap-foot-plant", "Hold planted feet"),
    );
    form.foot_plant = gate_toggle(before, form.foot_plant, first_pass);
}

fn person_ui(ui: &mut egui::Ui, person: &mut PersonChoice) {
    let largest = *person == PersonChoice::Largest;
    if ui
        .selectable_label(largest, tr!("ed-anim-mocap-largest", "Largest"))
        .clicked()
    {
        *person = PersonChoice::Largest;
    }
    let mut index = match *person {
        PersonChoice::Index(index) => index,
        _ => 0,
    };
    let numbered = matches!(person, PersonChoice::Index(_));
    if ui
        .selectable_label(numbered, tr!("ed-anim-mocap-numbered", "Number"))
        .clicked()
    {
        *person = PersonChoice::Index(index);
    }
    if numbered {
        let label = tr!("ed-anim-mocap-person-number", "Person number, by size");
        let response = ui.add(egui::DragValue::new(&mut index).range(0..=63).speed(0.1));
        crate::a11y_audit::named_drag_value(response, &label, index as f64);
        *person = PersonChoice::Index(index);
    }
    if let PersonChoice::Near { time, x, y } = *person {
        ui.label(tr!(
            "ed-anim-mocap-picked",
            "Picked at { $time } s, { $x } × { $y } px",
            time = format!("{time:.2}"),
            x = format!("{x:.0}"),
            y = format!("{y:.0}")
        ));
    }
}

fn run_ui(ui: &mut egui::Ui, state: &VideoMocap, tokens: &ThemeTokens, request: &mut Request) {
    ui.horizontal_wrapped(|ui| {
        let idle = state.running.is_none();
        if ui
            .add_enabled(idle, egui::Button::new(tr!("ed-anim-mocap-preview", "Preview")))
            .on_hover_text(tr!(
                "ed-anim-mocap-preview-hint",
                "Make the clips and show them here without writing a file"
            ))
            .clicked()
        {
            request.start = Some(false);
        }
        let folder = !state.form.out_dir.trim().is_empty();
        if ui
            .add_enabled(
                idle && folder,
                egui::Button::new(tr!("ed-anim-mocap-import", "Import")),
            )
            .on_disabled_hover_text(tr!(
                "ed-anim-mocap-needs-folder",
                "Enter an output folder for the clips"
            ))
            .clicked()
        {
            request.start = Some(true);
        }
        if let Some(running) = &state.running {
            if ui.button(tr!("ed-anim-mocap-cancel", "Cancel")).clicked() {
                request.cancel = true;
            }
            let context = running.job.context();
            ui.add(
                egui::ProgressBar::new(context.fraction().unwrap_or(0.0))
                    .desired_width(180.0)
                    .text(context.message()),
            );
            ui.ctx().request_repaint();
        }
    });
    if let Some(error) = &state.error {
        error.draw(ui);
    }
    if let Some(finished) = &state.finished
        && !finished.written.is_empty()
    {
        let names: Vec<String> = finished
            .written
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        ui.colored_label(
            tokens.muted,
            tr!(
                "ed-anim-mocap-wrote",
                "Wrote { $files }",
                files = names.join(", ")
            ),
        );
    }
}

fn result_ui(
    ui: &mut egui::Ui,
    world: &mut World,
    finished: &Finished,
    device: Option<&RenderDevice>,
    tokens: &ThemeTokens,
    (first_pass, request): (bool, &mut Request),
) {
    ui.separator();
    let time = {
        let mut state = world.resource_mut::<VideoMocap>();
        let view = &mut state.view;
        ui.horizontal(|ui| {
            let before = view.playing;
            ui.toggle_value(&mut view.playing, tr!("ed-anim-mocap-play", "Play"));
            view.playing = gate_toggle(before, view.playing, first_pass);
            let label = tr!("ed-anim-mocap-time", "Time");
            let response = ui.add(
                egui::Slider::new(&mut view.time, 0.0..=finished.duration().max(1e-3))
                    .suffix(" s")
                    .fixed_decimals(2),
            );
            crate::a11y_audit::name(response, egui::WidgetType::Slider, &label);
        });
        view.time
    };
    let height = ui.spacing().interact_size.y * 10.0;
    ui.columns(3, |columns| {
        columns[0].push_id("video-mocap-picture", |ui| {
            ui.strong(tr!("ed-anim-mocap-column-video", "Video"));
            let mut state = world.resource_mut::<VideoMocap>();
            picture_ui(ui, &mut state.view, height, tokens);
        });
        columns[1].push_id("video-mocap-points", |ui| {
            ui.strong(tr!("ed-anim-mocap-column-points", "Detected points"));
            points_ui(ui, finished, (time, height), tokens, request);
        });
        columns[2].push_id("video-mocap-result", |ui| {
            ui.strong(tr!("ed-anim-mocap-column-result", "Result"));
            character_ui(ui, world, finished, (time, height), device);
        });
    });
    report_ui(ui, finished, tokens);
}

/// The largest rectangle of an image's shape inside `outer`, centered.
fn fit(outer: egui::Rect, image: [f64; 2]) -> egui::Rect {
    let size = egui::vec2(image[0].max(1.0) as f32, image[1].max(1.0) as f32);
    let scale = (outer.width() / size.x).min(outer.height() / size.y).max(0.0);
    egui::Rect::from_center_size(outer.center(), size * scale)
}

fn picture_ui(ui: &mut egui::Ui, view: &mut ViewState, height: f32, tokens: &ThemeTokens) {
    let size = egui::vec2(ui.available_width(), height);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter().rect_filled(rect, 0.0, tokens.well);
    let texture = view
        .picture
        .as_mut()
        .filter(|(_, panel)| panel.is_open())
        .and_then(|(_, panel)| panel.texture_for(ui.ctx()));
    let spoken = if let Some(texture) = texture {
        let [width, height] = texture.size();
        let target = fit(rect, [width as f64, height as f64]);
        let whole = egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0));
        ui.painter()
            .image(texture.id(), target, whole, egui::Color32::WHITE);
        tr!("ed-anim-mocap-video-frame", "Video frame at the playhead")
    } else {
        let text = tr!("ed-anim-mocap-no-video", "No video");
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            &text,
            egui::TextStyle::Body.resolve(ui.style()),
            tokens.muted,
        );
        text
    };
    crate::a11y_audit::spoken_only(response, egui::WidgetType::Image, &spoken);
    if let Some(error) = &view.picture_error {
        error.draw(ui);
    }
}

/// The frame shown at `time`: the last one that is not later.
fn frame_at(finished: &Finished, time: f64) -> Option<usize> {
    let frames = &finished.build.points;
    let after = frames.partition_point(|frame| frame.time <= time);
    (!frames.is_empty()).then(|| after.saturating_sub(1))
}

fn points_ui(
    ui: &mut egui::Ui,
    finished: &Finished,
    (time, height): (f64, f32),
    tokens: &ThemeTokens,
    request: &mut Request,
) {
    let size = egui::vec2(ui.available_width(), height);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    ui.painter().rect_filled(rect, 0.0, tokens.well);
    let image = finished.build.info.image_size;
    let target = fit(rect, image);
    let scale = f64::from(target.width()) / image[0].max(1.0);
    let painter = ui.painter_at(rect);
    let mut people = 0;
    if let Some(index) = frame_at(finished, time) {
        let frame = &finished.build.points[index];
        let chosen = finished.build.captured.seen.get(index).copied().flatten();
        people = frame.people.len();
        for (number, person) in frame.people.iter().enumerate() {
            let color = if chosen == Some(number) {
                tokens.signal
            } else {
                tokens.muted
            };
            draw_person(
                &painter,
                person,
                (target.min, scale),
                finished.form.min_confidence,
                color,
            );
        }
        if response.clicked()
            && let Some(at) = response.interact_pointer_pos()
            && scale > 0.0
        {
            let pixel = (at - target.min) / scale as f32;
            request.pick = Some(PersonChoice::Near {
                time: frame.time,
                x: f64::from(pixel.x),
                y: f64::from(pixel.y),
            });
        }
    }
    let spoken = tr!(
        "ed-anim-mocap-points-spoken",
        "Detected points of { $people } people. Click a person to choose them for the next run.",
        people = people
    );
    crate::a11y_audit::name(response, egui::WidgetType::Image, &spoken);
}

/// The person's points and the lines between them; points below `min_confidence` are left out, as
/// the import leaves them out.
fn draw_person(
    painter: &egui::Painter,
    person: &PersonKeypoints,
    (origin, scale): (egui::Pos2, f64),
    min_confidence: f64,
    color: egui::Color32,
) {
    let at = |joint: usize| {
        let point = person.points.get(joint)?;
        (point.confidence >= min_confidence)
            .then(|| origin + egui::vec2((point.x * scale) as f32, (point.y * scale) as f32))
    };
    for (a, b) in LINKS {
        if let (Some(a), Some(b)) = (at(a), at(b)) {
            painter.line_segment([a, b], egui::Stroke::new(1.5, color));
        }
    }
    for point in (0..person.points.len()).filter_map(at) {
        painter.circle_filled(point, 2.0, color);
    }
}

fn character_ui(
    ui: &mut egui::Ui,
    world: &mut World,
    finished: &Finished,
    (time, height): (f64, f32),
    device: Option<&RenderDevice>,
) {
    let rig = &finished.character;
    let source = match &rig.mesh_source {
        Some(path) => MeshSource::Gltf(path.clone()),
        None if super::is_builtin_rig(&rig.name) => MeshSource::Demo,
        None => MeshSource::None,
    };
    let appearance = preview_mesh::controls(ui, world, View::VideoCapture, &rig.skeleton, source);
    let mut pose = rig.skeleton.bind_pose_pose();
    if let Some(clip) = finished.clip_at(time) {
        let local = (time - clip.start).clamp(0.0, f64::from(clip.clip.duration));
        clip.clip.sample_pose(local as f32, &mut pose);
    }
    let globals = rig.skeleton.globals(&pose, None);
    let id = "anim-video-mocap-preview";
    let mut orbit = orbit_state(ui, id, [0.0, 0.0, 1.0]);
    ui.allocate_ui(egui::vec2(ui.available_width(), height), |ui| {
        skinned_widget(
            ui,
            id,
            (&rig.skeleton, &globals),
            &mut orbit,
            None,
            &appearance,
            device,
        );
    });
    save_orbit(ui, id, orbit);
}

fn report_ui(ui: &mut egui::Ui, finished: &Finished, tokens: &ThemeTokens) {
    let report = finished.build.report();
    ui.label(tr!(
        "ed-anim-mocap-report",
        "{ $used } of { $frames } frames used, person { $person } of { $people }, confidence { $confidence } %",
        used = report.frames_used,
        frames = report.frames,
        person = report.person + 1,
        people = report.people,
        confidence = format!("{:.0}", report.confidence * 100.0)
    ));
    ui.label(tr!(
        "ed-anim-mocap-gaps",
        "{ $filled } gaps filled, { $long } too long to fill, { $contacts } steps",
        filled = report.gaps_filled.len(),
        long = report.gaps_long.len(),
        contacts = report.contacts
    ));
    for gap in &report.gaps_long {
        ui.colored_label(
            tokens.warn,
            tr!(
                "ed-anim-mocap-long-gap",
                "Gap: { $part }, { $from } to { $to } s",
                part = gap.part,
                from = format!("{:.2}", gap.from),
                to = format!("{:.2}", gap.to)
            ),
        );
    }
    for clip in &finished.build.clips {
        let quality = super::chosen_quality(clip, finished.form.solver);
        ui.label(tr!(
            "ed-anim-mocap-clip",
            "{ $name }: { $seconds } s, planted feet slide { $slide } cm",
            name = clip.clip.name.clone(),
            seconds = format!("{:.2}", clip.clip.duration),
            slide = format!("{:.1}", quality.foot_slide * 100.0)
        ));
    }
}
