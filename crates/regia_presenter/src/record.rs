// SPDX-License-Identifier: MPL-2.0
//! Recording the presented work (ADR-16768): size presets, the clean flag, and capture to video.
//!
//! The presenter cannot read a window back, so the host hands pictures over: after each drawn
//! frame it asks [`Presenter::frame_due`], captures its window when a slot is due, and answers
//! with [`Presenter::offer_frame`]. Hosts that serve egui's screenshot command call
//! [`Presenter::capture_with_egui`] instead. Neither call waits: a picture the encoder has no
//! room for is dropped and counted, and the video repeats the previous picture in its place.
//!
//! Encoding needs the `record` feature. Without it the presets still work and
//! [`Presenter::record_start`] answers [`RecordError::Unavailable`].

use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use egui::{ColorImage, Id, Vec2, vec2};

use crate::film::SAME_TIME_S;
use crate::{Overlay, Presenter};

/// Pixels per point a preset may be drawn at.
pub const SCALE_RANGE: RangeInclusive<f32> = 0.5..=4.0;
/// Frames per second a recording may have.
pub const FPS_RANGE: RangeInclusive<u32> = 1..=60;
/// Frames per second when the request names none.
pub const DEFAULT_FPS: u32 = 30;

/// How far the interface scale may be from the asked one and still count as applied.
const SCALE_TOLERANCE: f32 = 1e-3;

/// A picture size to record at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RecordPreset {
    /// 1920x1080.
    P1080,
    /// 2560x1440.
    P1440,
    /// 3840x2160.
    P2160,
    /// 1080x1920, upright.
    Vertical,
    /// 1440x2560, upright.
    Vertical1440,
    /// 2160x3840, upright.
    Vertical2160,
}

impl RecordPreset {
    /// Every preset: the wide ones, then the upright ones, each smallest first.
    pub const ALL: [Self; 6] = [
        Self::P1080,
        Self::P1440,
        Self::P2160,
        Self::Vertical,
        Self::Vertical1440,
        Self::Vertical2160,
    ];

    /// The preset's name in `presenter.record_preset`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
            Self::P2160 => "2160p",
            Self::Vertical => "vertical",
            Self::Vertical1440 => "vertical_1440p",
            Self::Vertical2160 => "vertical_2160p",
        }
    }

    /// The preset called `name`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|preset| preset.name() == name)
    }

    /// Width and height in pixels.
    pub const fn size(self) -> (u32, u32) {
        match self {
            Self::P1080 => (1920, 1080),
            Self::P1440 => (2560, 1440),
            Self::P2160 => (3840, 2160),
            Self::Vertical => (1080, 1920),
            Self::Vertical1440 => (1440, 2560),
            Self::Vertical2160 => (2160, 3840),
        }
    }
}

/// The size to draw at while recording: a preset and the interface scale inside it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordView {
    /// The picture size.
    pub preset: RecordPreset,
    /// Pixels per point, in [`SCALE_RANGE`].
    pub scale: f32,
}

impl RecordView {
    /// Width and height in pixels.
    pub const fn pixels(self) -> (u32, u32) {
        self.preset.size()
    }

    /// Width and height in egui points.
    pub fn points(self) -> Vec2 {
        let (width, height) = self.pixels();
        vec2(width as f32, height as f32) / self.scale
    }
}

/// The recording profile there is today.
pub const TUTORIAL_PROFILE: &str = "tutorial";
/// How long a profile lasts without a call when the request names no time.
pub const DEFAULT_LEASE: Duration = Duration::from_secs(120);
/// The shorter side of a tutorial's picture in points, at every size: the interface is as large
/// in a 1080p video as in a 4K one.
const TUTORIAL_SHORT_SIDE: f32 = 720.0;
/// When a resting pointer hides in a tutorial, in seconds.
pub const DEFAULT_IDLE_POINTER_S: f32 = 2.0;

/// How an app looks while a tutorial is recorded. The app reads [`Presenter::record_profile`]
/// every frame and changes its scale, theme, notifications and window for as long as there is
/// one, without writing any of it to its settings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RecordProfile {
    /// The profile's name.
    pub name: &'static str,
    /// The picture size.
    pub preset: RecordPreset,
    /// What the overlay paints.
    pub overlay: Overlay,
    /// The profile ends when no call came for this long: a script that was killed cannot put
    /// anything back itself.
    pub lease: Duration,
}

impl RecordProfile {
    /// The profile called `name` at `preset`, with every part of the overlay a viewer needs.
    pub fn named(name: &str, preset: RecordPreset) -> Option<Self> {
        (name == TUTORIAL_PROFILE).then_some(Self {
            name: TUTORIAL_PROFILE,
            preset,
            overlay: Overlay {
                captions: true,
                keys: true,
                controls: false,
                idle_pointer_s: Some(DEFAULT_IDLE_POINTER_S),
            },
            lease: DEFAULT_LEASE,
        })
    }

    /// The size and interface scale to draw at.
    pub fn view(&self) -> RecordView {
        let (width, height) = self.preset.size();
        RecordView {
            preset: self.preset,
            scale: width.min(height) as f32 / TUTORIAL_SHORT_SIDE,
        }
    }
}

/// The profile in force, and what it replaced.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ActiveProfile {
    profile: RecordProfile,
    before: (Option<RecordView>, Overlay),
    renewed: Instant,
}

/// Where a recording's hold is (see [`Presenter::record_hold`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HoldStatus {
    /// Frames of the video so far, the one being drawn included; the next one has this number.
    pub frames: u64,
    /// Seconds the recording still runs on without a call.
    pub holding_s: f64,
}

/// What to record, and where to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordRequest {
    /// The `.webm` file to write. It must not exist yet.
    pub file: PathBuf,
    /// The file as people may see it (project-relative); the only spelling that is ever shown
    /// or answered.
    pub shown: String,
    /// The project folder: paths under it are shown project-relative while recording.
    pub project: PathBuf,
    /// Frames per second, in [`FPS_RANGE`].
    pub fps: u32,
    /// Names and paths of the person recording that the app cannot know about. One of them in
    /// a drawn text, after redaction, ends the recording with [`RecordError::Private`].
    pub private: Vec<String>,
}

/// Where a recording is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RecordState {
    /// Nothing was recorded yet.
    #[default]
    Idle,
    /// Pictures are being taken.
    Recording,
    /// Stopped; the encoder is still writing the file.
    Finishing,
    /// The file is complete.
    Saved,
    /// The encoder failed; no file is left.
    Failed,
}

impl RecordState {
    /// The state's name in the `presenter.record_*` answers.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Recording => "recording",
            Self::Finishing => "finishing",
            Self::Saved => "saved",
            Self::Failed => "failed",
        }
    }
}

/// A recording's progress, and its result once it is [`RecordState::Saved`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecordStatus {
    /// Where it is.
    pub state: RecordState,
    /// The file, project-relative.
    pub path: String,
    /// Frames per second.
    pub fps: u32,
    /// Picture size in pixels; 0x0 until it is known.
    pub size: (u32, u32),
    /// Frames of the video: one for each slot asked for so far, whether or not its picture came.
    pub frames: u64,
    /// Pictures taken from the host.
    pub captured: u64,
    /// Pictures dropped because the encoder was busy or the picture came too late.
    pub dropped: u64,
    /// Pictures refused because they had another size.
    pub wrong_size: u64,
    /// Frames that repeat the previous picture, in place of a missing one.
    pub repeated: u64,
    /// Bytes of the finished file; 0 before that.
    pub bytes: u64,
}

/// Why a recording call was refused or failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordError {
    /// Built without the `record` feature.
    Unavailable,
    /// The presenter is off.
    Off,
    /// A recording is running or still being written.
    Busy,
    /// Nothing was started.
    NotRecording,
    /// A scale outside [`SCALE_RANGE`].
    BadScale,
    /// A frame rate outside [`FPS_RANGE`].
    BadFps,
    /// The file exists.
    FileExists,
    /// No picture was taken; how many were refused for their size.
    NoFrames {
        /// Pictures refused because they had another size than the preset.
        wrong_size: u64,
    },
    /// A drawn text had one of [`RecordRequest::private`]; no file is left.
    Private,
    /// The file or the encoder failed: a code and a message without absolute paths.
    Failed {
        /// The encoder's code (`encode_io`, `encode_failed`, ...).
        code: &'static str,
        /// What went wrong.
        message: String,
    },
}

/// One frame of a recording, claimed with [`Presenter::frame_due`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSlot {
    /// Which recording it belongs to, so a late picture never lands in the next one.
    pub(crate) recording: u64,
    /// The frame's number.
    pub(crate) index: u64,
}

impl FrameSlot {
    /// The frame's number in the video, from 0.
    pub const fn index(self) -> u64 {
        self.index
    }
}

/// A captured picture.
#[derive(Clone)]
pub enum Picture {
    /// 8-bit sRGB RGBA, rows top to bottom without padding.
    Rgba {
        /// Width in pixels.
        width: u32,
        /// Height in pixels.
        height: u32,
        /// `width * height * 4` bytes.
        pixels: Vec<u8>,
    },
    /// The answer to egui's screenshot command.
    Egui(Arc<ColorImage>),
}

impl Picture {
    /// Width and height in pixels.
    pub fn size(&self) -> (u32, u32) {
        match self {
            Self::Rgba { width, height, .. } => (*width, *height),
            Self::Egui(image) => (image.width() as u32, image.height() as u32),
        }
    }
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (width, height) = self.size();
        write!(f, "Picture({width}x{height})")
    }
}

/// The view asked for, and how far [`Presenter::size_window_with_egui`] got with it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ViewRequest {
    view: Option<RecordView>,
    sized: bool,
}

/// Where the clean flag sits in egui's memory, for widgets that only have the context.
fn clean_id() -> Id {
    Id::new("regia_presenter.clean")
}

/// Whether a recording wants a clean picture: an app hides its debug overlays, counters, debug
/// text and toasts while this is true. One map lookup; false where no presenter is mounted.
pub fn is_clean(ctx: &egui::Context) -> bool {
    ctx.data(|data| data.get_temp::<bool>(clean_id()))
        .unwrap_or(false)
}

/// Writes the flag [`is_clean`] reads.
pub(crate) fn publish_clean(ctx: &egui::Context, clean: bool) {
    if is_clean(ctx) != clean {
        ctx.data_mut(|data| data.insert_temp(clean_id(), clean));
    }
}

impl Presenter {
    /// Sets the size to record at; `None` goes back to the window's own size. Refused while a
    /// recording runs, because a video has one size.
    pub fn record_preset(&self, view: Option<RecordView>) -> Result<(), RecordError> {
        if view.is_some_and(|view| !SCALE_RANGE.contains(&view.scale)) {
            return Err(RecordError::BadScale);
        }
        if self.is_recording() {
            return Err(RecordError::Busy);
        }
        *self.view_request() = ViewRequest { view, sized: false };
        Ok(())
    }

    /// Puts a recording profile in force: its picture size, scale and overlay here, and the
    /// rest in the app, which reads [`Self::record_profile`]. `None` ends it and puts back what
    /// it replaced. Refused while a recording runs.
    pub fn set_record_profile(&self, profile: Option<RecordProfile>) -> Result<(), RecordError> {
        if self.is_recording() {
            return Err(RecordError::Busy);
        }
        self.end_profile();
        if let Some(profile) = profile {
            let before = (self.record_view(), self.overlay());
            self.record_preset(Some(profile.view()))?;
            self.set_overlay(profile.overlay);
            *self.active_profile() = Some(ActiveProfile {
                profile,
                before,
                renewed: Instant::now(),
            });
        }
        Ok(())
    }

    /// The profile in force.
    pub fn record_profile(&self) -> Option<RecordProfile> {
        self.active_profile().map(|active| active.profile)
    }

    fn active_profile(&self) -> MutexGuard<'_, Option<ActiveProfile>> {
        self.shared.profile.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A call came: the profile's lease starts over.
    pub(crate) fn renew_profile(&self) {
        if let Some(active) = self.active_profile().as_mut() {
            active.renewed = Instant::now();
        }
    }

    /// Ends the profile and puts back what it replaced.
    pub(crate) fn end_profile(&self) {
        let ended = self.active_profile().take();
        if let Some(ActiveProfile {
            before: (view, overlay),
            ..
        }) = ended
        {
            *self.view_request() = ViewRequest { view, sized: false };
            self.set_overlay(overlay);
        }
    }

    /// Ends a profile whose lease ran out by `now`, with its recording and the presenter: the
    /// script that asked for them is gone. A host that draws no frames calls it itself.
    pub fn check_profile(&self, now: Instant) {
        let over = self
            .active_profile()
            .is_some_and(|active| now.saturating_duration_since(active.renewed) > active.profile.lease);
        if over {
            self.stop();
        }
    }

    /// Keeps the recording running for `seconds` more without a call, on top of what is left of
    /// an earlier hold; with 0 it only asks. Answers the frame count and the time left, so a
    /// script can wait for the end of a hold and note the frame a step begins at.
    pub fn record_hold(&self, seconds: f64) -> Result<HoldStatus, RecordError> {
        if !self.is_recording() {
            return Err(RecordError::NotRecording);
        }
        let now = self.now_s();
        {
            let mut until = self.hold_until();
            *until = until.max(now) + seconds.max(0.0);
        }
        Ok(HoldStatus {
            frames: self.recorded_frames(now),
            holding_s: self.holding_s(),
        })
    }

    /// Seconds left of the hold.
    pub(crate) fn holding_s(&self) -> f64 {
        let left = *self.hold_until() - self.now_s();
        if left > SAME_TIME_S { left } else { 0.0 }
    }

    pub(crate) fn hold_until(&self) -> MutexGuard<'_, f64> {
        self.shared
            .hold_until_s
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The size to draw at, for a host that sizes its own window or viewport.
    pub fn record_view(&self) -> Option<RecordView> {
        self.view_request().view
    }

    /// Applies [`Self::record_view`] through egui: the interface scale first, then the window
    /// size on the next frame, because a window size in points is read at the current scale. For
    /// hosts whose backend serves egui viewport commands; call it every frame.
    pub fn size_window_with_egui(&self, ctx: &egui::Context) {
        let mut request = self.view_request();
        let Some(view) = request.view.filter(|_| !request.sized) else {
            return;
        };
        if (ctx.pixels_per_point() - view.scale).abs() > SCALE_TOLERANCE {
            ctx.set_pixels_per_point(view.scale);
            ctx.request_repaint();
        } else {
            request.sized = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(view.points()));
        }
    }

    /// Whether pictures are being taken now (one atomic load).
    pub fn is_recording(&self) -> bool {
        self.shared.clean.load(Ordering::Acquire)
    }

    /// The clean-mode flag: set exactly while a recording runs. For the parts of an app that
    /// draw without an egui context; the others call [`is_clean`].
    pub fn clean_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.clean)
    }

    /// Asks egui's backend for a screenshot when a frame is due and records the one that came
    /// back. Call it once per frame, after [`Self::show`].
    pub fn capture_with_egui(&self, ctx: &egui::Context) {
        let answered: Vec<(FrameSlot, Arc<ColorImage>)> = ctx.input(|input| {
            input
                .events
                .iter()
                .filter_map(|event| match event {
                    egui::Event::Screenshot { user_data, image, .. } => {
                        let slot = user_data.data.as_ref()?.downcast_ref::<FrameSlot>()?;
                        Some((*slot, Arc::clone(image)))
                    }
                    _ => None,
                })
                .collect()
        });
        for (slot, image) in answered {
            self.offer_frame(slot, Picture::Egui(image));
        }
        if let Some(slot) = self.frame_due() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(slot)));
        }
    }
}

#[cfg(not(feature = "record"))]
impl Presenter {
    /// Starts a recording. This build has no encoder.
    pub fn record_start(&self, _request: RecordRequest) -> Result<(), RecordError> {
        Err(RecordError::Unavailable)
    }

    /// Stops the recording. This build has no encoder.
    pub fn record_stop(&self) -> Result<RecordStatus, RecordError> {
        Err(RecordError::Unavailable)
    }

    /// The recording's progress: always [`RecordState::Idle`] in this build.
    pub fn record_status(&self) -> RecordStatus {
        RecordStatus::default()
    }

    /// The video's length at `now` seconds: no video in this build.
    fn recorded_frames(&self, _now: f64) -> u64 {
        0
    }

    /// The frame to capture now: none in this build.
    pub fn frame_due(&self) -> Option<FrameSlot> {
        None
    }

    /// Whether a picture offered now would be kept: always in this build.
    pub(crate) fn record_has_room(&self) -> bool {
        true
    }

    /// Records a picture. Does nothing in this build.
    pub fn offer_frame(&self, _slot: FrameSlot, _picture: Picture) {}
}

#[cfg(feature = "record")]
impl Presenter {
    /// Starts recording to `request.file`. The presenter must be on, the file must not exist,
    /// and its folder is made when it is missing. Clean mode and the on-screen redaction begin
    /// with the next drawn frame, and only frames drawn after that are captured.
    pub fn record_start(&self, request: RecordRequest) -> Result<(), RecordError> {
        if !self.is_active() {
            return Err(RecordError::Off);
        }
        if !FPS_RANGE.contains(&request.fps) {
            return Err(RecordError::BadFps);
        }
        let size = self.record_view().map(RecordView::pixels);
        let mut recording = self.recording();
        if recording.as_ref().is_some_and(crate::recorder::Recorder::is_busy) {
            return Err(RecordError::Busy);
        }
        let id = recording.as_ref().map_or(0, |last| last.id() + 1);
        *recording = Some(crate::recorder::Recorder::start(id, request, size)?);
        *self.hold_until() = 0.0;
        self.shared.clean.store(true, Ordering::Release);
        Ok(())
    }

    /// Stops the recording and answers how far the file is. The encoder may still have pictures
    /// to write, and this call does not wait for it: the first answer is usually
    /// [`RecordState::Finishing`], and calling again answers [`RecordState::Saved`] when the
    /// file is complete, or the error that ended it.
    pub fn record_stop(&self) -> Result<RecordStatus, RecordError> {
        let mut recording = self.recording();
        let Some(recorder) = recording.as_mut() else {
            return Err(RecordError::NotRecording);
        };
        self.shared.clean.store(false, Ordering::Release);
        recorder.stop();
        recorder.result()
    }

    /// Whether the encoder keeps up: a picture offered now would be kept.
    pub(crate) fn record_has_room(&self) -> bool {
        self.recording()
            .as_ref()
            .is_none_or(crate::recorder::Recorder::has_room)
    }

    /// The recording's progress, or the result of the last one.
    pub fn record_status(&self) -> RecordStatus {
        self.recording()
            .as_mut()
            .map_or_else(RecordStatus::default, crate::recorder::Recorder::status)
    }

    /// The video's length in frames at `now` seconds, the frame being drawn included.
    fn recorded_frames(&self, now: f64) -> u64 {
        self.recording()
            .as_ref()
            .map_or(0, |recorder| recorder.frames_at(now))
    }

    /// The frame to capture now, when one is due. Ask once per drawn frame, after
    /// [`Self::show`]; `None` until a whole frame has been drawn in clean mode.
    pub fn frame_due(&self) -> Option<FrameSlot> {
        if !self.is_recording() {
            return None;
        }
        let now = self.now_s();
        let mut recording = self.recording();
        let recorder = recording.as_mut()?;
        let slot = recorder.frame_due(now);
        if !recorder.is_recording() {
            // The encoder failed: the app gets its overlays back, `record_stop` tells why.
            self.shared.clean.store(false, Ordering::Release);
        }
        slot
    }

    /// Hands over the picture for `slot`. Never waits: with a full queue the picture is dropped
    /// and counted. A picture for a finished recording is ignored.
    pub fn offer_frame(&self, slot: FrameSlot, picture: Picture) {
        if let Some(recorder) = self.recording().as_mut() {
            recorder.offer(slot, picture);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_have_the_documented_sizes_and_names() {
        let sizes: Vec<_> = RecordPreset::ALL.map(|p| (p.name(), p.size())).into();
        assert_eq!(
            sizes,
            [
                ("1080p", (1920, 1080)),
                ("1440p", (2560, 1440)),
                ("2160p", (3840, 2160)),
                ("vertical", (1080, 1920)),
                ("vertical_1440p", (1440, 2560)),
                ("vertical_2160p", (2160, 3840)),
            ]
        );
        for preset in RecordPreset::ALL {
            assert_eq!(RecordPreset::from_name(preset.name()), Some(preset));
        }
        assert_eq!(RecordPreset::from_name("720p"), None);
    }

    #[test]
    fn the_scale_sets_points_and_its_range_is_checked() {
        let presenter = Presenter::new();
        let view = |scale| {
            Some(RecordView {
                preset: RecordPreset::P2160,
                scale,
            })
        };
        presenter.record_preset(view(2.0)).expect("in range");
        assert_eq!(
            presenter.record_view().map(RecordView::points),
            Some(vec2(1920.0, 1080.0))
        );
        for scale in [0.4, 4.1, f32::NAN] {
            assert_eq!(presenter.record_preset(view(scale)), Err(RecordError::BadScale));
        }
        assert_eq!(presenter.record_view().map(|v| v.scale), Some(2.0), "kept");
        presenter.record_preset(None).expect("cleared");
        assert_eq!(presenter.record_view(), None);
    }

    #[test]
    fn egui_hosts_get_the_scale_first_and_then_the_window_size() {
        let ctx = egui::Context::default();
        let presenter = Presenter::new();
        presenter
            .record_preset(Some(RecordView {
                preset: RecordPreset::Vertical,
                scale: 2.0,
            }))
            .expect("preset");
        let mut sizes = Vec::new();
        for _ in 0..4 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                presenter.size_window_with_egui(ui.ctx());
            });
            output.textures_delta.clear();
            for viewport in output.viewport_output.values() {
                for command in &viewport.commands {
                    if let egui::ViewportCommand::InnerSize(size) = command {
                        sizes.push((ctx.pixels_per_point(), *size));
                    }
                }
            }
        }
        assert_eq!(sizes, [(2.0, vec2(540.0, 960.0))], "sent once, at the new scale");
    }

    #[test]
    fn the_clean_flag_reaches_widgets_through_the_context() {
        let ctx = egui::Context::default();
        assert!(!is_clean(&ctx));
        publish_clean(&ctx, true);
        assert!(is_clean(&ctx));
        publish_clean(&ctx, false);
        assert!(!is_clean(&ctx));
    }

    #[cfg(not(feature = "record"))]
    #[test]
    fn a_build_without_the_encoder_says_so() {
        let presenter = Presenter::new();
        presenter.start(None).expect("start");
        let request = RecordRequest {
            file: "x.webm".into(),
            shown: "x.webm".into(),
            project: ".".into(),
            fps: DEFAULT_FPS,
            private: Vec::new(),
        };
        assert_eq!(presenter.record_start(request), Err(RecordError::Unavailable));
        assert_eq!(presenter.record_stop(), Err(RecordError::Unavailable));
        assert_eq!(presenter.record_status().state, RecordState::Idle);
        assert_eq!(presenter.frame_due(), None);
        assert!(!presenter.is_recording());
    }
}
