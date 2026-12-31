// SPDX-License-Identifier: MPL-2.0
//! The editor window of a headless editor, drawn offscreen for the presenter, and what a recording
//! changes in the editor while it runs (ADR-16955).
//!
//! A headless editor has no window. When the presenter is on, [`FilmStage`] draws the same
//! [`EditorShell`] a windowed editor shows into a texture of the recording's size, so calls are
//! paced, outlined and captioned as in a window, and hands each due frame to the encoder.
//!
//! While a recording runs, time is film time (`regia_presenter::FilmClock`): the interface, the
//! edit world and the play world all move one video frame per drawn frame, and stand still when
//! there is nothing to show. A slow machine gives the same video as a fast one, later.
//!
//! A recording profile ([`regia_presenter::RecordProfile`]) fixes the scale and the theme through
//! [`crate::editor_prefs::set_session_prefs`]: the user's preferences are neither read nor
//! written, so nothing has to be put back after a crash or a kill.

use std::time::{Duration, Instant};

use regia_app::TimeUpdateStrategy;
use regia_ecs::prelude::{Resource, World, bevy_ecs};
use regia_presenter::{FilmClock, FilmStep, FrameSlot, Picture, Presenter, RecordProfile, RecordView};
use regia_render::RenderDevice;

use crate::editor_prefs::{CUSTOM_THEME_PREF, PrefValue, TEXT_SCALE_PREF, set_session_prefs};
use crate::pane_texture::{EguiNative, PanePath, PaneTextures};
use crate::shell::EditorShell;
use crate::ui_routes::ShellPresenter;

/// The picture drawn when the presenter is on and no size was asked for.
const DEFAULT_PIXELS: (u32, u32) = (1920, 1080);
/// The theme of every recording profile.
const PROFILE_THEME: &str = "regia-dark";
const TARGET_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// The preferences a profile puts in force on a display of `native` pixels per point.
fn profile_prefs(profile: &RecordProfile, native: f32) -> [(&'static str, PrefValue); 4] {
    let scale = profile.view().scale / native.max(f32::EPSILON);
    [
        ("appearance.ui_scale", PrefValue::Float(f64::from(scale))),
        ("appearance.theme", PrefValue::Text(PROFILE_THEME.to_owned())),
        (CUSTOM_THEME_PREF, PrefValue::Text(String::new())),
        (TEXT_SCALE_PREF, PrefValue::Float(1.0)),
    ]
}

/// Puts the profile's look in force, or ends it when there is none. Call it every frame before
/// the shell draws; `native` is the display's own scale.
pub fn apply_profile(world: &mut World, native: f32) {
    let Some(state) = world.get_resource::<ShellPresenter>() else {
        return;
    };
    match state.presenter().record_profile() {
        Some(profile) => set_session_prefs(world, &profile_prefs(&profile, native)),
        None => set_session_prefs(world, &[]),
    }
}

/// The windowed editor's size before a recording asked for another one.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
struct SizeBefore {
    before: [u32; 2],
    asked: [u32; 2],
}

/// The size to give the editor's window now, in pixels, when it has to change: the recording's
/// when one is asked for, and the earlier size once that is over. `current` is the window's size.
pub fn window_size(world: &mut World, current: [u32; 2]) -> Option<[u32; 2]> {
    let view = world
        .get_resource::<ShellPresenter>()
        .and_then(|state| state.presenter().record_view())
        .map(|view| <[u32; 2]>::from(view.pixels()));
    let held = world.get_resource::<SizeBefore>().copied();
    match (view, held) {
        (Some(asked), Some(held)) if held.asked == asked => None,
        (Some(asked), held) => {
            let before = held.map_or(current, |held| held.before);
            world.insert_resource(SizeBefore { before, asked });
            Some(asked)
        }
        (None, Some(held)) => {
            world.remove_resource::<SizeBefore>();
            Some(held.before)
        }
        (None, None) => None,
    }
}

/// What to do with the picture of the window's frame just drawn, when the recording wants it.
pub fn window_frame(world: &World) -> Option<regia_render::ScreenshotCallback> {
    let presenter = world.get_resource::<ShellPresenter>()?.presenter().clone();
    let slot = presenter.frame_due()?;
    Some(Box::new(move |image| match image {
        Ok(image) => offer(&presenter, slot, image.width, image.height, image.rgba),
        Err(err) => tracing::warn!(target: "regia_editor", "recording: a frame was not read back: {err}"),
    }))
}

fn offer(presenter: &Presenter, slot: FrameSlot, width: u32, height: u32, pixels: Vec<u8>) {
    presenter.offer_frame(
        slot,
        Picture::Rgba {
            width,
            height,
            pixels,
        },
    );
}

/// The clock a world had before film time, and the one film time gave it.
#[derive(Resource, Debug, Clone, Copy)]
struct FilmTime {
    before: TimeUpdateStrategy,
    set: TimeUpdateStrategy,
}

/// Gives `world` the film's step for its next frame, or its own clock back. A clock someone else
/// set in between (a `play.step`, a render-out) is left alone.
fn pace(world: &mut World, step: FilmStep) {
    let now = world
        .get_resource::<TimeUpdateStrategy>()
        .copied()
        .unwrap_or_default();
    let held = world.get_resource::<FilmTime>().copied();
    let set = match step {
        FilmStep::Live => {
            if let Some(held) = held {
                if now == held.set {
                    world.insert_resource(held.before);
                }
                world.remove_resource::<FilmTime>();
            }
            return;
        }
        FilmStep::Filmed(step) => TimeUpdateStrategy::ManualDuration(step),
        FilmStep::Still => TimeUpdateStrategy::ManualDuration(Duration::ZERO),
    };
    let before = match held {
        Some(held) if now != held.set => return,
        Some(held) => held.before,
        None => now,
    };
    world.insert_resource(FilmTime { before, set });
    if now != set {
        world.insert_resource(set);
    }
}

/// The offscreen editor window of a headless editor.
pub struct FilmStage {
    device: RenderDevice,
    presenter: Presenter,
    clock: FilmClock,
    last: Instant,
    step: FilmStep,
    /// The window's contents, made when the presenter is first switched on.
    window: Option<OffscreenWindow>,
}

impl FilmStage {
    /// Mounts the presenter in `world`. `None` without a render device: such an editor answers
    /// `presenter_not_mounted`.
    pub fn mount(world: &mut World) -> Option<Self> {
        let device = world.get_resource::<RenderDevice>()?.clone();
        let (presenter, clock) = Presenter::filmed();
        crate::ui_routes::mount(world, presenter.clone());
        Some(Self {
            device,
            presenter,
            clock,
            last: Instant::now(),
            step: FilmStep::Live,
            window: None,
        })
    }

    /// Before the worlds advance: moves the clock and paces both worlds by it.
    pub fn begin_frame(&mut self, edit: &mut World, play: Option<&mut World>) {
        let now = Instant::now();
        let real = now.duration_since(self.last);
        self.last = now;
        // A pending wait or step on the game is part of the picture: the viewer sees the game run.
        let waits = regia_agent::is_waiting(edit) || play.as_deref().is_some_and(regia_agent::is_waiting);
        self.step = self.clock.advance(real, waits);
        pace(edit, self.step);
        if let Some(play) = play {
            pace(play, self.step);
        }
    }

    /// Whether the loop should draw the next frame at once instead of idling.
    #[must_use]
    pub fn wants_frames(&self) -> bool {
        matches!(self.step, FilmStep::Filmed(_))
    }

    /// Draws the window and hands the picture over when one is due. `false`, with nothing done,
    /// while the presenter is off.
    pub fn draw(&mut self, world: &mut World, play: Option<&mut World>) -> bool {
        if !self.presenter.is_active() {
            set_session_prefs(world, &[]);
            return false;
        }
        let _span = tracing::info_span!(target: "regia_editor", "film_frame").entered();
        let window = self
            .window
            .get_or_insert_with(|| OffscreenWindow::new(&self.device, world));
        if matches!(self.step, FilmStep::Filmed(_)) {
            // Thumbnails finish on their own thread; the film waits for them.
            crate::preview_worker::wait_idle();
        }
        let view = Canvas::of(self.presenter.record_view());
        apply_profile(world, view.native);
        let frame = window.lay_out(world, play, view, &self.clock, self.step);
        window.apply_panes(&self.device, world);
        // Asked after drawing: the overlay's last paint belongs to the frame.
        let slot = self.presenter.frame_due();
        match window.paint(&self.device, view, frame, slot.is_some()) {
            Ok(Some(pixels)) => {
                if let Some(slot) = slot {
                    let (width, height) = view.pixels;
                    offer(&self.presenter, slot, width, height, pixels);
                }
            }
            Ok(None) => {}
            Err(err) => tracing::warn!(target: "regia_editor", "recording: a frame was not read back: {err}"),
        }
        true
    }
}

/// The size and scale the window is drawn at.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Canvas {
    pixels: (u32, u32),
    native: f32,
}

impl Canvas {
    fn of(view: Option<RecordView>) -> Self {
        Self {
            pixels: view.map_or(DEFAULT_PIXELS, RecordView::pixels),
            native: view.map_or(1.0, |view| view.scale),
        }
    }
}

struct OffscreenWindow {
    ctx: egui::Context,
    renderer: egui_wgpu::Renderer,
    shell: EditorShell,
    target: Option<(Canvas, wgpu::Texture)>,
}

impl OffscreenWindow {
    fn new(device: &RenderDevice, world: &mut World) -> Self {
        let root = world
            .get_resource::<crate::agent_ext::EditorProject>()
            .and_then(|project| project.root.clone());
        if !world.contains_resource::<PaneTextures>() {
            world.insert_resource(PaneTextures::new(PanePath::from_env()));
        }
        Self {
            ctx: egui::Context::default(),
            renderer: egui_wgpu::Renderer::new(&device.device, TARGET_FORMAT, Default::default()),
            shell: EditorShell::new(Some(device.clone()), root),
            target: None,
        }
    }

    fn lay_out(
        &mut self,
        world: &mut World,
        mut play: Option<&mut World>,
        view: Canvas,
        clock: &FilmClock,
        step: FilmStep,
    ) -> egui::FullOutput {
        // egui reads the interface scale of the last frame here, as a windowed editor does.
        let points = view.native * self.ctx.zoom_factor();
        let mut input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(view.pixels.0 as f32, view.pixels.1 as f32) / points,
            )),
            time: Some(clock.seconds()),
            focused: true,
            ..Default::default()
        };
        if let FilmStep::Filmed(step) = step {
            input.predicted_dt = step.as_secs_f32();
        }
        input
            .viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(view.native);
        let ctx = self.ctx.clone();
        let output = ctx.run_ui(input, |ui| {
            self.shell.ui(ui, world, play.as_deref_mut());
        });
        self.shell.frame_effects(&ctx, world);
        output
    }

    /// Uploads the frame's textures and, when `wanted`, paints it and reads the pixels back.
    fn paint(
        &mut self,
        device: &RenderDevice,
        view: Canvas,
        mut frame: egui::FullOutput,
        wanted: bool,
    ) -> Result<Option<Vec<u8>>, String> {
        for (id, deltas) in &frame.textures_delta.set {
            for delta in deltas {
                self.renderer
                    .update_texture(&device.device, &device.queue, *id, delta);
            }
        }
        let pixels = if wanted {
            let jobs = self
                .ctx
                .tessellate(std::mem::take(&mut frame.shapes), frame.pixels_per_point);
            self.render(device, view, &jobs, frame.pixels_per_point).map(Some)
        } else {
            Ok(None)
        };
        for id in &frame.textures_delta.free {
            self.renderer.free_texture(id);
        }
        frame.textures_delta.clear();
        pixels
    }

    /// Registers what the viewport panes drew this frame with the renderer.
    fn apply_panes(&mut self, device: &RenderDevice, world: &World) {
        if let Some(textures) = world.get_resource::<PaneTextures>() {
            textures.apply(&mut EguiNative {
                renderer: &mut self.renderer,
                device: &device.device,
            });
        }
    }

    fn render(
        &mut self,
        device: &RenderDevice,
        view: Canvas,
        jobs: &[egui::ClippedPrimitive],
        pixels_per_point: f32,
    ) -> Result<Vec<u8>, String> {
        let (width, height) = view.pixels;
        if self.target.as_ref().is_none_or(|(made, _)| *made != view) {
            self.target = None;
        }
        let (_, texture) = self.target.get_or_insert_with(|| {
            let texture = device.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("recorded editor window"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: TARGET_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
            (view, texture)
        });
        crate::ui_capture::paint_and_read(
            device,
            &mut self.renderer,
            texture,
            jobs,
            &egui_wgpu::ScreenDescriptor {
                size_in_pixels: [width, height],
                pixels_per_point,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor_prefs::EditorPreferences;
    use regia_presenter::RecordPreset;

    fn strategy(world: &World) -> TimeUpdateStrategy {
        world.resource::<TimeUpdateStrategy>().to_owned()
    }

    #[test]
    fn film_time_paces_a_world_and_gives_its_clock_back() {
        let mut world = World::new();
        world.init_resource::<TimeUpdateStrategy>();
        let frame = Duration::from_millis(100);
        pace(&mut world, FilmStep::Filmed(frame));
        assert_eq!(strategy(&world), TimeUpdateStrategy::ManualDuration(frame));
        pace(&mut world, FilmStep::Still);
        assert_eq!(
            strategy(&world),
            TimeUpdateStrategy::ManualDuration(Duration::ZERO)
        );
        // A step the agent asked for owns the clock until it puts the film's back.
        let theirs = TimeUpdateStrategy::ManualDuration(Duration::from_millis(7));
        world.insert_resource(theirs);
        pace(&mut world, FilmStep::Filmed(frame));
        assert_eq!(strategy(&world), theirs);
        world.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
        pace(&mut world, FilmStep::Live);
        assert_eq!(strategy(&world), TimeUpdateStrategy::Automatic);
    }

    #[test]
    fn a_profile_changes_the_look_and_the_window_and_its_end_brings_both_back() {
        type End = fn(&Presenter);
        let ends: [(&str, End); 3] = [
            ("the runner finished", |presenter| {
                presenter.set_record_profile(None).expect("not recording");
            }),
            ("the runner failed", Presenter::stop),
            ("the runner was killed", |presenter| {
                let lease = presenter.record_profile().expect("in force").lease;
                presenter.check_profile(std::time::Instant::now() + lease + Duration::from_secs(1));
            }),
        ];
        for (case, end) in ends {
            let mut world = World::new();
            let presenter = Presenter::new();
            crate::ui_routes::mount(&mut world, presenter.clone());
            let mut prefs = EditorPreferences::default();
            prefs
                .set("appearance.ui_scale", &PrefValue::Float(1.25))
                .expect("scale");
            prefs
                .set("appearance.theme", &PrefValue::Text("paper".into()))
                .expect("theme");
            let saved = prefs.to_text();
            world.insert_resource(prefs);
            assert_eq!(window_size(&mut world, [1280, 800]), None, "{case}");

            presenter.start(None).expect("start");
            let profile = RecordProfile::named("tutorial", RecordPreset::P1080).expect("known");
            presenter.set_record_profile(Some(profile)).expect("profile");
            apply_profile(&mut world, 1.0);
            let prefs = world.resource::<EditorPreferences>();
            assert_eq!(prefs.float("appearance.ui_scale"), 1.5, "{case}");
            assert_eq!(prefs.text("appearance.theme"), PROFILE_THEME, "{case}");
            assert_eq!(
                prefs.to_text(),
                saved,
                "a kill of the editor leaves nothing to put back"
            );
            assert_eq!(window_size(&mut world, [1280, 800]), Some([1920, 1080]), "{case}");
            assert_eq!(window_size(&mut world, [1920, 1080]), None, "{case}");

            end(&presenter);
            apply_profile(&mut world, 1.0);
            let prefs = world.resource::<EditorPreferences>();
            assert_eq!(prefs.float("appearance.ui_scale"), 1.25, "{case}");
            assert_eq!(prefs.text("appearance.theme"), "paper", "{case}");
            assert_eq!(prefs.to_text(), saved, "{case}");
            assert_eq!(window_size(&mut world, [1920, 1080]), Some([1280, 800]), "{case}");
            assert_eq!(window_size(&mut world, [1280, 800]), None, "{case}");
        }
    }
}
