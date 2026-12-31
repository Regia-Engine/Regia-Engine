// SPDX-License-Identifier: MPL-2.0
//! Shot section thumbnails on the Sequence Timeline cut row (SEQ-08, ADR-14895).
//!
//! Each shot in the timeline's active [`ShotSequence`] can display a rendered thumbnail captured
//! from the shot's camera (`Shot::effective_camera()`, with its active take applied) at a chosen
//! frame (frame 0 by default, a per-shot pinned frame, or the playhead when refreshed inside the
//! shot).
//!
//! - **On-demand refresh only**: thumbnails are never re-rendered automatically during editing.
//!   An edit to a shot or to sequence keys inside that shot's time span changes that shot's
//!   [`shot_content_hash`] and marks only that shot [`ShotThumbStatus::Stale`] until refreshed.
//! - **Preferences**: visibility (`seq.shot_thumbs`) and size (`seq.shot_thumb_size`: `small`,
//!   `medium`, `large`) live in [`EditorPreferences`], never in `.seq.ron` or `.shots.ron`.
//! - **Derived-data cache**: rendered PNGs are stored atomically under
//!   `<project>/.regia/derived/shot-thumbs/<hash>_f<frame>_<w>x<h>.png` and never written into the
//!   sequence or shot document.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use regia_agent::protocol::RpcError;
use regia_core::math::Vec3;
use regia_ecs::prelude::*;
use regia_framework::sequencer::edit::EditError;
use regia_framework::sequencer::{Channel, Sequence, SequencePlayer};
use regia_framework::shots::{Shot, ShotSequence};
use regia_render::{
    DeviceFrameRenderer, DirectionalLightUniform, ExtractedCamera, ExtractedTarget, ExtractedView,
    FrameQuality, RenderDevice,
};
use regia_scene::prelude::{GlobalTransform, Transform};
use serde_json::{Value, json};

use crate::editor_prefs::{EditorPreferences, PrefValue};
use crate::render::{KeepAlive, VIEWPORT_EXPOSURE_EV};
use crate::seq_curve_panel::{SeqCurvePanel, player_of, project_root};
use crate::thumb_cache::fnv1a64;

/// Editor preference key toggling shot thumbnail drawing on the timeline cut row.
pub const SHOT_THUMBS_PREF: &str = "seq.shot_thumbs";
/// Editor preference key choosing the shot thumbnail display size (`small`, `medium`, `large`).
pub const SHOT_THUMB_SIZE_PREF: &str = "seq.shot_thumb_size";
/// Allowed choices for [`SHOT_THUMB_SIZE_PREF`].
pub const SHOT_THUMB_SIZES: &[&str] = &["small", "medium", "large"];

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Display size tier for shot thumbnails (stored in [`EditorPreferences`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ShotThumbSize {
    /// Compact strip (36 pt tall, 96x54 px render).
    Small,
    /// Standard strip (52 pt tall, 160x90 px render).
    #[default]
    Medium,
    /// Detailed strip (76 pt tall, 240x135 px render).
    Large,
}

impl ShotThumbSize {
    /// Protocol and preference string (`small`, `medium`, `large`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "small" => Some(Self::Small),
            "medium" => Some(Self::Medium),
            "large" => Some(Self::Large),
            _ => None,
        }
    }

    /// Timeline cut-row height in logical points (scaled automatically by egui `ui_scale`).
    #[must_use]
    pub const fn row_height(self) -> f32 {
        match self {
            Self::Small => 36.0,
            Self::Medium => 52.0,
            Self::Large => 76.0,
        }
    }

    /// Fixed low-resolution render extent `(width, height)` in pixels.
    #[must_use]
    pub const fn pixel_size(self) -> (u32, u32) {
        match self {
            Self::Small => (96, 54),
            Self::Medium => (160, 90),
            Self::Large => (240, 135),
        }
    }
}

/// Freshness state of a shot's thumbnail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShotThumbStatus {
    /// Never rendered yet.
    None,
    /// Rendered and matches the shot's current content hash, chosen frame and size.
    Current,
    /// Rendered earlier, but the shot, sequence keys in its span, active take or frame changed
    /// since then — or its camera could not be evaluated.
    Stale,
}

impl ShotThumbStatus {
    /// Lowercase protocol name (`none`, `current`, `stale`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Current => "current",
            Self::Stale => "stale",
        }
    }
}

/// Cached state for one shot thumbnail, keyed by shot name.
#[derive(Default)]
pub struct ShotThumbEntry {
    /// Optional per-shot pinned local frame (`None` defaults to frame 0 of the shot).
    pub pinned_frame: Option<u64>,
    /// Content hash when this entry was last rendered.
    pub rendered_hash: Option<u64>,
    /// Local frame number when this entry was last rendered.
    pub rendered_frame: Option<u64>,
    /// Size tier when this entry was last rendered.
    pub rendered_size: Option<ShotThumbSize>,
    /// `true` when the last refresh skipped rendering because the shot camera was missing/invalid.
    pub camera_missing: bool,
    /// Decoded/rendered thumbnail pixels in memory.
    pub image: Option<egui::ColorImage>,
    /// Lazily uploaded egui texture handle.
    pub texture: Option<egui::TextureHandle>,
    /// FNV-1a 64-bit hash of the rendered RGBA bytes.
    pub image_hash: Option<u64>,
    /// `"gpu"`, `"disk"` or `"cpu_fallback"` for diagnostics.
    pub source: Option<&'static str>,
}

impl std::fmt::Debug for ShotThumbEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShotThumbEntry")
            .field("pinned_frame", &self.pinned_frame)
            .field("rendered_hash", &self.rendered_hash)
            .field("rendered_frame", &self.rendered_frame)
            .field("rendered_size", &self.rendered_size)
            .field("camera_missing", &self.camera_missing)
            .field("has_image", &self.image.is_some())
            .field("image_hash", &self.image_hash)
            .field("source", &self.source)
            .finish()
    }
}

/// Per-shot thumbnail cache stored on the timeline (view/cache state; never saved in documents,
/// never pushed to the undo stack).
#[derive(Debug, Default)]
pub struct ShotThumbCache {
    /// Entries keyed by shot name.
    pub entries: BTreeMap<String, ShotThumbEntry>,
    /// Counter of explicit render operations performed (for diagnostics and tests).
    pub renders: u64,
    /// Counter of derived-data disk cache hits.
    pub disk_hits: u64,
}

impl ShotThumbCache {
    /// Returns the chosen local frame for `shot_name` (pinned frame or frame `0`).
    #[must_use]
    pub fn chosen_frame(&self, shot_name: &str) -> u64 {
        self.entries
            .get(shot_name)
            .and_then(|e| e.pinned_frame)
            .unwrap_or(0)
    }

    /// Evaluates the freshness status of `shot` without rendering anything.
    #[must_use]
    pub fn status_of(
        &self,
        shot: &Shot,
        shot_start: f64,
        shot_end: f64,
        sequence: Option<&Sequence>,
        fps: f32,
        size: ShotThumbSize,
    ) -> ShotThumbStatus {
        let Some(entry) = self.entries.get(&shot.name) else {
            return ShotThumbStatus::None;
        };
        if entry.camera_missing {
            return ShotThumbStatus::Stale;
        }
        let Some(rendered_hash) = entry.rendered_hash else {
            return ShotThumbStatus::None;
        };
        let expected_frame = self.chosen_frame(&shot.name);
        let current_hash = shot_content_hash(shot, shot_start, shot_end, sequence, expected_frame, fps);
        if rendered_hash == current_hash
            && entry.rendered_frame == Some(expected_frame)
            && entry.rendered_size == Some(size)
            && entry.image.is_some()
        {
            ShotThumbStatus::Current
        } else {
            ShotThumbStatus::Stale
        }
    }

    /// Lazily uploads the cached image for `shot_name` to an egui texture and returns its id.
    pub fn texture_id(&mut self, ctx: &egui::Context, shot_name: &str) -> Option<egui::TextureId> {
        let entry = self.entries.get_mut(shot_name)?;
        let image = entry.image.as_ref()?;
        let handle = entry.texture.get_or_insert_with(|| {
            let key = format!(
                "shot_thumb:{}:{:016x}:{}",
                shot_name,
                entry.rendered_hash.unwrap_or(0),
                entry.rendered_frame.unwrap_or(0)
            );
            ctx.load_texture(key, image.clone(), egui::TextureOptions::LINEAR)
        });
        Some(handle.id())
    }
}

/// Reads whether shot thumbnails are enabled from [`EditorPreferences`] (defaults to `true`).
#[must_use]
pub fn thumbs_enabled(world: &World) -> bool {
    world
        .get_resource::<EditorPreferences>()
        .and_then(|prefs| match prefs.get(SHOT_THUMBS_PREF) {
            Some(PrefValue::Bool(b)) => Some(b),
            _ => None,
        })
        .unwrap_or(true)
}

/// Reads the preferred [`ShotThumbSize`] from [`EditorPreferences`] (defaults to `Medium`).
#[must_use]
pub fn thumb_size(world: &World) -> ShotThumbSize {
    world
        .get_resource::<EditorPreferences>()
        .and_then(|prefs| match prefs.get(SHOT_THUMB_SIZE_PREF) {
            Some(PrefValue::Text(s)) => ShotThumbSize::parse(&s),
            _ => None,
        })
        .unwrap_or(ShotThumbSize::Medium)
}

/// Effective height of the timeline's Cut row: compact (`CUT_ROW`) when thumbnails are off or
/// no shot list is loaded, otherwise [`ShotThumbSize::row_height`].
#[must_use]
pub fn cut_row_height(enabled: bool, size: ShotThumbSize, has_shots: bool) -> f32 {
    if enabled && has_shots {
        size.row_height()
    } else {
        super::CUT_ROW
    }
}

/// Derived-data folder for cached shot thumbnails: `<project>/.regia/derived/shot-thumbs`.
#[must_use]
pub fn derived_cache_dir(root: &Path) -> PathBuf {
    regia_core::brand::project_state_dir(root)
        .join("derived")
        .join("shot-thumbs")
}

/// Cache PNG path for `(content_hash, frame, size)`.
#[must_use]
pub fn derived_cache_file(root: &Path, content_hash: u64, frame: u64, size: ShotThumbSize) -> PathBuf {
    let (w, h) = size.pixel_size();
    derived_cache_dir(root).join(format!("{content_hash:016x}_f{frame}_{w}x{h}.png"))
}

/// Deterministic content hash of `shot` and the sequence keys/sections affecting `[shot_start,
/// shot_end)` plus the sampled frame values at `frame`.
///
/// Editing a key strictly inside another shot's time range does not alter this hash, so only the
/// edited shot becomes stale.
#[must_use]
pub fn shot_content_hash(
    shot: &Shot,
    shot_start: f64,
    shot_end: f64,
    sequence: Option<&Sequence>,
    frame: u64,
    fps: f32,
) -> u64 {
    let mut h = FNV_OFFSET;
    h = fnv1a64(b"shot_thumb_v1\0", h);
    if let Ok(ron_text) = ron::ser::to_string(shot) {
        h = fnv1a64(ron_text.as_bytes(), h);
    } else {
        h = fnv1a64(shot.name.as_bytes(), h);
        h = fnv1a64(&shot.effective_duration().to_bits().to_le_bytes(), h);
    }
    h = fnv1a64(&[0], h);
    h = fnv1a64(&frame.to_le_bytes(), h);

    if let Some(seq) = sequence {
        let eps = 1.0e-5_f64;
        let in_window = |t: f32| -> bool {
            let td = f64::from(t);
            td + eps >= shot_start && td < shot_end - eps
        };
        let span_overlaps =
            |s: f32, e: f32| -> bool { f64::from(s) < shot_end - eps && f64::from(e) > shot_start + eps };
        for track in seq.tracks.iter().filter(|t| t.enabled) {
            let mut matched = false;
            match &track.keys {
                Channel::Float(keys) => {
                    for k in keys.iter().filter(|k| in_window(k.time)) {
                        if !matched {
                            h = fnv1a64(track.name.as_bytes(), h);
                            matched = true;
                        }
                        h = fnv1a64(&k.time.to_bits().to_le_bytes(), h);
                        h = fnv1a64(&k.value.to_bits().to_le_bytes(), h);
                    }
                }
                Channel::Vec3(keys) => {
                    for k in keys.iter().filter(|k| in_window(k.time)) {
                        if !matched {
                            h = fnv1a64(track.name.as_bytes(), h);
                            matched = true;
                        }
                        h = fnv1a64(&k.time.to_bits().to_le_bytes(), h);
                        for v in k.value {
                            h = fnv1a64(&v.to_bits().to_le_bytes(), h);
                        }
                    }
                }
                Channel::Bool(keys) => {
                    for k in keys.iter().filter(|k| in_window(k.time)) {
                        if !matched {
                            h = fnv1a64(track.name.as_bytes(), h);
                            matched = true;
                        }
                        h = fnv1a64(&k.time.to_bits().to_le_bytes(), h);
                        h = fnv1a64(&[u8::from(k.value)], h);
                    }
                }
                Channel::Clip(secs) => {
                    for s in secs.iter().filter(|s| span_overlaps(s.start, s.end)) {
                        h = fnv1a64(s.clip.as_bytes(), h);
                        h = fnv1a64(&s.start.to_bits().to_le_bytes(), h);
                        h = fnv1a64(&s.end.to_bits().to_le_bytes(), h);
                    }
                }
                Channel::Effect(secs) => {
                    for s in secs.iter().filter(|s| span_overlaps(s.start, s.end)) {
                        h = fnv1a64(s.effect.as_bytes(), h);
                        h = fnv1a64(&s.start.to_bits().to_le_bytes(), h);
                        h = fnv1a64(&s.end.to_bits().to_le_bytes(), h);
                        h = fnv1a64(&s.seed.to_le_bytes(), h);
                    }
                }
                Channel::Sub(secs) => {
                    for s in secs.iter().filter(|s| span_overlaps(s.start, s.end)) {
                        h = fnv1a64(s.sequence.as_bytes(), h);
                        h = fnv1a64(&s.start.to_bits().to_le_bytes(), h);
                        h = fnv1a64(&s.end.to_bits().to_le_bytes(), h);
                    }
                }
                Channel::Video(secs) => {
                    for s in secs.iter().filter(|s| span_overlaps(s.start, s.end)) {
                        h = fnv1a64(s.video.as_bytes(), h);
                        h = fnv1a64(&s.start.to_bits().to_le_bytes(), h);
                        h = fnv1a64(&s.end.to_bits().to_le_bytes(), h);
                    }
                }
                Channel::Audio(_) | Channel::Event(_) => {}
            }
        }
        // Also hash the sampled sequence values at the thumbnail's exact frame time so a
        // bracketing key edit that changes the picture at the thumbnail frame marks it stale.
        let safe_fps = if fps.is_finite() && fps > 0.0 {
            f64::from(fps)
        } else {
            30.0
        };
        let local_t = (frame as f64 / safe_fps).clamp(0.0, f64::from(shot.effective_duration()));
        let seq_frame = seq.sample(shot_start + local_t);
        for v in &seq_frame.values {
            h = fnv1a64(v.target.as_bytes(), h);
            h = fnv1a64(v.property.as_bytes(), h);
            match v.value {
                regia_framework::sequencer::ChannelValue::Float(x) => {
                    h = fnv1a64(&x.to_bits().to_le_bytes(), h);
                }
                regia_framework::sequencer::ChannelValue::Vec3(arr) => {
                    for x in arr {
                        h = fnv1a64(&x.to_bits().to_le_bytes(), h);
                    }
                }
                regia_framework::sequencer::ChannelValue::Bool(b) => {
                    h = fnv1a64(&[u8::from(b)], h);
                }
            }
        }
    }
    h
}

/// Sampled shot camera parameters passed to GPU and software thumbnail renderers.
#[derive(Clone, Copy)]
struct ShotCameraFrame {
    eye: Vec3,
    target: Vec3,
    up: Vec3,
    fov_y: f32,
    fade: f32,
    fade_color: [f32; 3],
}

/// Validates that `shot`'s active camera can be sampled at `local_t`, returning the sampled camera
/// frame or `None` when the camera binding/path is missing.
fn sample_shot_camera(shot: &Shot, local_t: f64) -> Option<ShotCameraFrame> {
    let cam = shot.effective_camera();
    if cam.path.keys.is_empty() {
        return None;
    }
    let single = ShotSequence {
        version: regia_framework::shots::SHOT_SEQUENCE_FORMAT_VERSION,
        name: shot.name.clone(),
        fps: 30.0,
        shots: vec![shot.clone()],
    };
    let sample = single.sample(local_t)?;
    if !sample.eye.is_finite()
        || !sample.target.is_finite()
        || !sample.fov_y_degrees.is_finite()
        || (sample.target - sample.eye).length_squared() < 1e-8
    {
        return None;
    }
    Some(ShotCameraFrame {
        eye: sample.eye,
        target: sample.target,
        up: regia_render::view_math::camera_view_up(sample.target - sample.eye, sample.up),
        fov_y: sample.fov_y_degrees.clamp(1.0, 170.0).to_radians(),
        fade: sample.fade.clamp(0.0, 1.0),
        fade_color: sample.fade_color,
    })
}

/// Encodes an [`egui::ColorImage`] to PNG bytes.
fn encode_png(image: &egui::ColorImage) -> Option<Vec<u8>> {
    let w = u32::try_from(image.size[0]).ok()?;
    let h = u32::try_from(image.size[1]).ok()?;
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, w, h);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().ok()?;
    let rgba: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
    writer.write_image_data(&rgba).ok()?;
    drop(writer);
    Some(out)
}

/// Decodes PNG bytes into an [`egui::ColorImage`] if dimensions match `(expected_w, expected_h)`.
fn decode_png(bytes: &[u8], expected_w: u32, expected_h: u32) -> Option<egui::ColorImage> {
    let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0u8; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    if info.width != expected_w || info.height != expected_h || info.color_type != png::ColorType::Rgba {
        return None;
    }
    let slice = &buf[..info.buffer_size()];
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [info.width as usize, info.height as usize],
        slice,
    ))
}

/// Atomically writes `bytes` to `path` via a unique temp file in the same directory then rename.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let id = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("png.tmp.{}.{}", std::process::id(), id));
    regia_agent::confined_fs::write(&tmp, bytes)?;
    regia_agent::confined_fs::rename(&tmp, path)
}

/// Renders a shot frame via the GPU [`DeviceFrameRenderer`] when a [`RenderDevice`] exists in
/// `world` (matching render-out's framing).
fn render_shot_gpu(
    world: &mut World,
    cam: &ShotCameraFrame,
    width: u32,
    height: u32,
) -> Option<egui::ColorImage> {
    let ShotCameraFrame {
        eye,
        target,
        up,
        fov_y,
        fade,
        fade_color,
    } = *cam;
    let device = world.get_resource::<RenderDevice>()?.clone();
    regia_scene::prelude::propagate_transforms(world);
    crate::mesh_source::resolve_mesh_sources(world);
    let mut frame = crate::render::extract(world);
    if frame.directional.is_none() {
        frame.directional = Some(DirectionalLightUniform::new(
            [-0.45, -0.75, -0.5],
            [1.0, 0.97, 0.92],
            100_000.0,
        ));
    }
    frame.quality = FrameQuality::EDITOR;
    frame.views = vec![ExtractedView {
        camera: ExtractedCamera {
            eye: eye.to_array(),
            target: target.to_array(),
            up: up.to_array(),
            fov_y,
            near: 0.1,
            far: 500.0,
        },
        viewport: [0.0, 0.0, 1.0, 1.0],
        order: 0,
        clear: true,
        target: ExtractedTarget::Window,
        layer_mask: u32::MAX,
        post: regia_render::PostSettings::default(),
    }];
    let mut keep = KeepAlive::default();
    keep.hold(&frame, 1);
    let mut scene = frame.frame_scene(0, width, height);
    scene.post = None;
    scene.exposure_ev = VIEWPORT_EXPOSURE_EV;
    scene.depth_prepass = false;
    scene.directional_shadows = false;
    let sky_material = crate::render::sky_material();
    let sky = crate::render::sky_sphere();
    crate::render::push_sky(&mut scene.meshes, &sky.0, &sky.1, &sky_material, eye, 200.0);
    static RENDERER: OnceLock<Mutex<DeviceFrameRenderer>> = OnceLock::new();
    let renderer = RENDERER.get_or_init(|| Mutex::new(DeviceFrameRenderer::new()));
    let mut guard = renderer.lock().unwrap_or_else(|e| e.into_inner());
    let renderer = guard.get(&device);
    renderer.set_next_view_up(up.to_array());
    let mut result = renderer.render_offscreen(&device, &scene).ok()?;
    if fade > 0.0 {
        apply_fade(&mut result.pixels, fade, fade_color);
    }
    Some(egui::ColorImage::from_rgba_unmultiplied(
        [result.width as usize, result.height as usize],
        &result.pixels,
    ))
}

/// Deterministic CPU camera-projection thumbnail fallback when no GPU [`RenderDevice`] is in the
/// world (headless unit tests): projects horizon, sky/ground gradient, scene entity markers and
/// shot fade from `(eye, target, fov_y)`.
fn render_shot_software(
    world: &mut World,
    cam: &ShotCameraFrame,
    width: u32,
    height: u32,
) -> egui::ColorImage {
    let ShotCameraFrame {
        eye,
        target,
        up,
        fov_y,
        fade,
        fade_color,
    } = *cam;
    let w = width.max(1) as usize;
    let h = height.max(1) as usize;
    let mut rgba = vec![0u8; w * h * 4];
    let fwd = (target - eye).normalize_or_zero();
    let up_hint = if up == Vec3::Y && fwd.y.abs() > 0.98 {
        Vec3::Z
    } else {
        up
    };
    let right = fwd.cross(up_hint).normalize_or_zero();
    let up = right.cross(fwd).normalize_or_zero();
    let tan_half = (fov_y * 0.5).tan().max(0.05);
    let aspect = w as f32 / h as f32;

    for y in 0..h {
        let ndc_y = 1.0 - 2.0 * (y as f32 + 0.5) / h as f32;
        for x in 0..w {
            let ndc_x = 2.0 * (x as f32 + 0.5) / w as f32 - 1.0;
            let ray =
                (fwd + right * (ndc_x * tan_half * aspect) + up * (ndc_y * tan_half)).normalize_or_zero();
            let (r, g, b) = if ray.y >= 0.0 {
                let t = ray.y.clamp(0.0, 1.0);
                (
                    0.42 * (1.0 - t) + 0.14 * t,
                    0.56 * (1.0 - t) + 0.28 * t,
                    0.76 * (1.0 - t) + 0.52 * t,
                )
            } else {
                let t = (-ray.y).clamp(0.0, 1.0);
                let hit_t = if eye.y > 0.0 {
                    -eye.y / ray.y.min(-1e-3)
                } else {
                    10.0
                };
                let gx = eye.x + ray.x * hit_t;
                let gz = eye.z + ray.z * hit_t;
                let checker = ((gx.floor() as i64 + gz.floor() as i64) & 1) == 0;
                let base = if checker { 0.26 } else { 0.20 };
                let shade = base * (1.0 - 0.35 * t);
                (shade, shade * 1.02, shade * 1.06)
            };
            let idx = (y * w + x) * 4;
            rgba[idx] = (r.clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba[idx + 1] = (g.clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba[idx + 2] = (b.clamp(0.0, 1.0) * 255.0).round() as u8;
            rgba[idx + 3] = 255;
        }
    }

    // Project scene entities as colored markers so scene edits and camera framing read clearly.
    let f_y = 0.5 * h as f32 / tan_half;
    let cx = 0.5 * w as f32;
    let cy = 0.5 * h as f32;
    let mut query = world.query::<(Entity, &Transform, Option<&GlobalTransform>)>();
    let positions: Vec<(u64, Vec3)> = query
        .iter(world)
        .map(|(e, tf, g)| {
            let p = g.map_or(tf.translation, |gt| Vec3::from(gt.0.translation));
            (e.to_bits(), p)
        })
        .collect();
    for (bits, pos) in positions {
        let rel = pos - eye;
        let z = rel.dot(fwd);
        if z <= 0.1 {
            continue;
        }
        let sx = cx + (rel.dot(right) / z) * f_y;
        let sy = cy - (rel.dot(up) / z) * f_y;
        let rad = ((0.4 / z) * f_y).clamp(2.0, 14.0);
        let min_x = (sx - rad).floor().max(0.0) as usize;
        let max_x = (sx + rad).ceil().min((w - 1) as f32) as usize;
        let min_y = (sy - rad).floor().max(0.0) as usize;
        let max_y = (sy + rad).ceil().min((h - 1) as f32) as usize;
        let cr = (120 + ((bits.wrapping_mul(37)) & 0x7f)) as u8;
        let cg = (120 + ((bits.wrapping_mul(73)) & 0x7f)) as u8;
        let cb = (120 + ((bits.wrapping_mul(113)) & 0x7f)) as u8;
        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let idx = (py * w + px) * 4;
                rgba[idx] = cr;
                rgba[idx + 1] = cg;
                rgba[idx + 2] = cb;
                rgba[idx + 3] = 255;
            }
        }
    }

    if fade > 0.0 {
        apply_fade(&mut rgba, fade, fade_color);
    }
    egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba)
}

fn apply_fade(rgba: &mut [u8], fade: f32, fade_color: [f32; 3]) {
    let f = fade.clamp(0.0, 1.0);
    let inv = 1.0 - f;
    let fc = fade_color.map(|c| c.clamp(0.0, 1.0) * 255.0 * f);
    let (chunks, _) = rgba.as_chunks_mut::<4>();
    for px in chunks {
        px[0] = (f32::from(px[0]) * inv + fc[0]).clamp(0.0, 255.0).round() as u8;
        px[1] = (f32::from(px[1]) * inv + fc[1]).clamp(0.0, 255.0).round() as u8;
        px[2] = (f32::from(px[2]) * inv + fc[2]).clamp(0.0, 255.0).round() as u8;
    }
}

/// Refreshes one shot thumbnail on demand (never writes `.seq.ron` or `.shots.ron` and pushes no
/// undo entry).
pub fn refresh_shot(
    world: &mut World,
    cache: &mut ShotThumbCache,
    shots: &ShotSequence,
    shot_index: usize,
    sequence: Option<&Sequence>,
    override_frame: Option<u64>,
) -> ShotThumbStatus {
    let _span = tracing::info_span!(
        target: "regia_editor",
        "seq_shot_thumb_refresh",
        shot = shot_index
    )
    .entered();
    let Some(shot) = shots.shots.get(shot_index) else {
        return ShotThumbStatus::None;
    };
    let size = thumb_size(world);
    let (w, h) = size.pixel_size();
    let shot_start = shots.shot_start(shot_index);
    let shot_end = shot_start + f64::from(shot.effective_duration());
    let fps = if shots.fps.is_finite() && shots.fps > 0.0 {
        shots.fps
    } else {
        30.0
    };
    let frame = override_frame.unwrap_or_else(|| cache.chosen_frame(&shot.name));
    let local_t = (frame as f64 / f64::from(fps)).clamp(0.0, f64::from(shot.effective_duration()));
    let content_hash = shot_content_hash(shot, shot_start, shot_end, sequence, frame, fps);

    let Some(cam_frame) = sample_shot_camera(shot, local_t) else {
        let entry = cache.entries.entry(shot.name.clone()).or_default();
        entry.camera_missing = true;
        return ShotThumbStatus::Stale;
    };

    let root = project_root(world);
    let cache_path = root
        .as_deref()
        .map(|r| derived_cache_file(r, content_hash, frame, size));

    let (image, source) = if let Some(path) = &cache_path
        && let Ok(bytes) = regia_agent::confined_fs::read(path)
        && let Some(decoded) = decode_png(&bytes, w, h)
    {
        cache.disk_hits = cache.disk_hits.saturating_add(1);
        (decoded, "disk")
    } else {
        cache.renders = cache.renders.saturating_add(1);
        let (img, src) = if let Some(gpu_img) = render_shot_gpu(world, &cam_frame, w, h) {
            (gpu_img, "gpu")
        } else {
            (render_shot_software(world, &cam_frame, w, h), "cpu_fallback")
        };
        if let Some(path) = &cache_path
            && let Some(png_bytes) = encode_png(&img)
            && let Err(err) = write_atomic(path, &png_bytes)
        {
            tracing::warn!(
                target: "regia_editor",
                "failed to cache shot thumbnail at {}: {err}",
                path.display()
            );
        }
        (img, src)
    };

    let rgba_bytes: Vec<u8> = image.pixels.iter().flat_map(|c| c.to_array()).collect();
    let img_hash = fnv1a64(&rgba_bytes, FNV_OFFSET);
    let entry = cache.entries.entry(shot.name.clone()).or_default();
    if let Some(f) = override_frame {
        entry.pinned_frame = Some(f);
    }
    entry.rendered_hash = Some(content_hash);
    entry.rendered_frame = Some(frame);
    entry.rendered_size = Some(size);
    entry.camera_missing = false;
    entry.image = Some(image);
    entry.texture = None;
    entry.image_hash = Some(img_hash);
    entry.source = Some(source);
    ShotThumbStatus::Current
}

/// Refreshes every shot in `shots` on demand.
pub fn refresh_all(
    world: &mut World,
    cache: &mut ShotThumbCache,
    shots: &ShotSequence,
    sequence: Option<&Sequence>,
) -> Vec<ShotThumbStatus> {
    let _span = tracing::info_span!(
        target: "regia_editor",
        "seq_shot_thumbs_refresh_all",
        shots = shots.shots.len()
    )
    .entered();
    (0..shots.shots.len())
        .map(|i| refresh_shot(world, cache, shots, i, sequence, None))
        .collect()
}

/// Serializes one shot's thumbnail state for `editor.seq_timeline_state` and
/// `editor.seq_shot_thumbs`.
#[must_use]
pub fn shot_thumb_json(
    world: &World,
    cache: &ShotThumbCache,
    shots: &ShotSequence,
    shot_index: usize,
    sequence: Option<&Sequence>,
) -> Value {
    let Some(shot) = shots.shots.get(shot_index) else {
        return Value::Null;
    };
    let size = thumb_size(world);
    let shot_start = shots.shot_start(shot_index);
    let shot_end = shot_start + f64::from(shot.effective_duration());
    let fps = if shots.fps.is_finite() && shots.fps > 0.0 {
        shots.fps
    } else {
        30.0
    };
    let status = cache.status_of(shot, shot_start, shot_end, sequence, fps, size);
    let entry = cache.entries.get(&shot.name);
    let frame = cache.chosen_frame(&shot.name);
    let current_hash = shot_content_hash(shot, shot_start, shot_end, sequence, frame, fps);
    let cached_on_disk = project_root(world)
        .is_some_and(|root| derived_cache_file(&root, current_hash, frame, size).is_file());
    json!({
        "status": status.name(),
        "frame": frame,
        "pinned_frame": entry.and_then(|e| e.pinned_frame),
        "hash": format!("{current_hash:016x}"),
        "image_hash": entry.and_then(|e| e.image_hash).map(|h| format!("{h:016x}")),
        "cached_on_disk": cached_on_disk,
        "camera_missing": entry.is_some_and(|e| e.camera_missing),
        "source": entry.and_then(|e| e.source),
    })
}

fn thumb_error(code: &'static str, message: impl Into<String>) -> RpcError {
    super::rpc(EditError {
        code,
        message: message.into(),
    })
}

/// Resolves a `shot` parameter (integer index or shot name string).
fn resolve_shot_index(shots: &ShotSequence, value: &Value) -> Result<usize, RpcError> {
    if let Some(i) = value.as_u64().and_then(|n| usize::try_from(n).ok()) {
        if i < shots.shots.len() {
            return Ok(i);
        }
        return Err(thumb_error(
            "seq_thumb_bad_shot",
            format!("shot index {i} out of range (0..{})", shots.shots.len()),
        ));
    }
    if let Some(name) = value.as_str() {
        return shots
            .shots
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| thumb_error("seq_thumb_bad_shot", format!("no shot named `{name}`")));
    }
    Err(RpcError::invalid_params("`shot` must be a shot index or name"))
}

/// `editor.seq_shot_thumbs`: inspect or refresh shot thumbnails on demand, pin a thumbnail frame,
/// or toggle/resize thumbnail display preferences.
pub(super) fn seq_shot_thumbs(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let op = params.get("op").and_then(Value::as_str).unwrap_or("state");

    if op == "prefs" {
        if let Some(enabled) = params.get("enabled") {
            let b = enabled
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params("`enabled` must be a boolean"))?;
            let mut prefs = world.get_resource_or_insert_with(EditorPreferences::default);
            let _ = prefs.set(SHOT_THUMBS_PREF, &PrefValue::Bool(b));
        }
        if let Some(size_val) = params.get("size") {
            let s = size_val
                .as_str()
                .ok_or_else(|| RpcError::invalid_params("`size` must be a string"))?;
            if ShotThumbSize::parse(s).is_none() {
                return Err(thumb_error(
                    "seq_thumb_bad_size",
                    format!("unknown size `{s}` (small, medium, large)"),
                ));
            }
            let mut prefs = world.get_resource_or_insert_with(EditorPreferences::default);
            let _ = prefs.set(SHOT_THUMB_SIZE_PREF, &PrefValue::Text(s.to_string()));
        }
        let enabled = thumbs_enabled(world);
        let size = thumb_size(world);
        return Ok(json!({
            "op": "prefs",
            "enabled": enabled,
            "size": size.name(),
            "row_height": cut_row_height(enabled, size, true),
        }));
    }

    let mut panel = SeqCurvePanel {
        player: world.get_resource::<SeqCurvePanel>().and_then(|p| p.player),
        ..SeqCurvePanel::default()
    };
    if let Some(id) = params.get("player").and_then(Value::as_u64) {
        panel.player = Some(Entity::from_bits(id));
    }
    let player_entity = player_of(world, &panel);
    let sequence = player_entity
        .and_then(|e| world.get::<SequencePlayer>(e))
        .map(|p| p.sequence().clone());
    let playhead = player_entity
        .and_then(|e| world.get::<SequencePlayer>(e))
        .map_or(0.0, SequencePlayer::time);
    let shots = super::cut_host(world, &panel).and_then(|h| super::shots_of(world, h));
    let Some(shots) = shots else {
        return Err(thumb_error(
            "seq_thumb_no_shots",
            "no shot sequence is loaded on the timeline",
        ));
    };

    let mut timeline = world.remove_resource::<super::SeqTimeline>().unwrap_or_default();
    let result: Result<Value, RpcError> = (|| {
        match op {
            "state" => {}
            "refresh" => {
                let all = params.get("all").and_then(Value::as_bool).unwrap_or(false);
                if all || params.get("shot").is_none() {
                    refresh_all(world, &mut timeline.shot_thumbs, &shots, sequence.as_ref());
                } else {
                    let shot_val = params
                        .get("shot")
                        .ok_or_else(|| RpcError::invalid_params("`shot` or `all: true` required"))?;
                    let idx = resolve_shot_index(&shots, shot_val)?;
                    let use_playhead = params
                        .get("use_playhead")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let override_frame = if use_playhead {
                        let start = shots.shot_start(idx);
                        let end = start + f64::from(shots.shots[idx].effective_duration());
                        if playhead < start - 1.0e-5 || playhead > end + 1.0e-5 {
                            return Err(thumb_error(
                                "seq_thumb_playhead_outside",
                                format!(
                                    "playhead {playhead:.3} s is outside shot `{}` ({start:.3}..{end:.3} s)",
                                    shots.shots[idx].name
                                ),
                            ));
                        }
                        let fps = if shots.fps.is_finite() && shots.fps > 0.0 {
                            f64::from(shots.fps)
                        } else {
                            30.0
                        };
                        Some(((playhead - start).max(0.0) * fps).round() as u64)
                    } else {
                        None
                    };
                    refresh_shot(
                        world,
                        &mut timeline.shot_thumbs,
                        &shots,
                        idx,
                        sequence.as_ref(),
                        override_frame,
                    );
                }
            }
            "pin_frame" => {
                let shot_val = params
                    .get("shot")
                    .ok_or_else(|| RpcError::invalid_params("`shot` is required for `pin_frame`"))?;
                let idx = resolve_shot_index(&shots, shot_val)?;
                let frame = match params.get("frame") {
                    None | Some(Value::Null) => None,
                    Some(v) => Some(v.as_u64().ok_or_else(|| {
                        RpcError::invalid_params("`frame` must be a non-negative integer or null")
                    })?),
                };
                let entry = timeline
                    .shot_thumbs
                    .entries
                    .entry(shots.shots[idx].name.clone())
                    .or_default();
                entry.pinned_frame = frame;
            }
            other => {
                return Err(thumb_error(
                    "seq_thumb_bad_op",
                    format!("unknown op `{other}` (state, refresh, pin_frame, prefs)"),
                ));
            }
        }
        let enabled = thumbs_enabled(world);
        let size = thumb_size(world);
        let list: Vec<Value> = (0..shots.shots.len())
            .map(|i| {
                json!({
                    "index": i,
                    "name": shots.shots[i].name,
                    "thumbnail": shot_thumb_json(world, &timeline.shot_thumbs, &shots, i, sequence.as_ref()),
                })
            })
            .collect();
        Ok(json!({
            "op": op,
            "enabled": enabled,
            "size": size.name(),
            "row_height": cut_row_height(enabled, size, !shots.shots.is_empty()),
            "renders": timeline.shot_thumbs.renders,
            "disk_hits": timeline.shot_thumbs.disk_hits,
            "cache_dir": project_root(world).map(|r| derived_cache_dir(&r).display().to_string()),
            "shots": list,
        }))
    })();
    world.insert_resource(timeline);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seq_timeline::SeqTimeline;
    use regia_framework::sequencer::edit::timeline::{CutPose, still_shot};

    /// Taking a rendered pin back makes the shot's frame 0 again: the thumbnail is stale until it
    /// is rendered at that frame.
    #[test]
    fn resetting_a_rendered_pin_makes_the_thumbnail_stale_at_frame_zero() {
        let mut world = World::new();
        let pose = CutPose {
            position: [0.0, 1.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
            fov_degrees: 50.0,
        };
        let shots = ShotSequence {
            version: regia_framework::shots::SHOT_SEQUENCE_FORMAT_VERSION,
            name: "s".into(),
            fps: 30.0,
            shots: vec![still_shot("one", pose, 2.0)],
        };
        let mut player = SequencePlayer::new(Sequence::default());
        player.set_shots(Some(shots));
        world.spawn(player);
        world.init_resource::<SeqTimeline>();
        let mut call = |params: Value| {
            let out = seq_shot_thumbs(&mut world, &params).expect("call");
            let thumb = &out["shots"][0]["thumbnail"];
            (thumb["status"].clone(), thumb["frame"].clone())
        };
        call(json!({ "op": "pin_frame", "shot": 0, "frame": 15 }));
        assert_eq!(
            call(json!({ "op": "refresh", "shot": 0 })),
            (json!("current"), json!(15))
        );
        assert_eq!(
            call(json!({ "op": "pin_frame", "shot": 0, "frame": null })),
            (json!("stale"), json!(0))
        );
        assert_eq!(
            call(json!({ "op": "refresh", "shot": 0 })),
            (json!("current"), json!(0))
        );
    }
}
