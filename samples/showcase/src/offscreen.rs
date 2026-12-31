// SPDX-License-Identifier: MIT-0
//! Offscreen measurement of the showcase scene (ADR-16446).
//!
//! No window is opened. Each frame places the camera with [`crate::measure::orbit_eye`],
//! updates the app, then draws the extracted frame through
//! `RuntimeRenderer::render_window_views_offscreen`. That call records the same
//! `FrameRenderer::render_into` a window would, and does not copy the image back.
//! `FrameRenderer::render_offscreen` is the capture path: it forces deterministic
//! capture and reads every pixel, so a timing run does not use it. After the draw
//! returns, `RenderDevice::wait_idle` blocks until the device has finished the
//! work that draw submitted. The bound time is from the start of the draw until
//! that wait returns.

use std::time::Instant;

use regia::prelude::*;
use regia_core::math::Vec3;
use regia_render::{Camera, ExtractedFrame, RenderDevice, RuntimeRenderer};
use regia_scene::{GlobalTransform, Transform};

use crate::app::look_rotation;
use crate::measure::{self, TimeStats};

/// Updates that may pass before extraction has a view and a mesh.
const SETTLE_LIMIT: u32 = 60;

/// One measured frame, milliseconds.
struct Sample {
    bound_ms: f64,
    encode_ms: f64,
    wait_ms: f64,
    timer_ms: f64,
}

enum DrawError {
    /// Extraction has not produced a view and a mesh yet.
    NotReady,
    /// The draw or the GPU wait failed.
    Failed(String),
}

/// Figures printed after a finished run.
#[derive(Clone, Debug, PartialEq)]
pub struct OffscreenReport {
    /// Target width, pixels.
    pub width: u32,
    /// Target height, pixels.
    pub height: u32,
    /// Frames dropped before the samples.
    pub warmup: u32,
    /// Samples kept.
    pub frames: u32,
    /// Draw start through GPU completion.
    pub bound: TimeStats,
    /// Draw start through the draw's return, before the wait.
    pub encode: TimeStats,
    /// `RenderDevice::wait_idle` after the draw.
    pub wait: TimeStats,
    /// The renderer's own GPU timer (`frame_ms`). Zero where timestamps are off.
    pub timer: TimeStats,
    /// Adapter name.
    pub adapter: String,
    /// Backend name (`Metal`, `Vulkan`, ...).
    pub backend: String,
    /// Fallback codes, comma-separated.
    pub fallbacks: String,
    /// Internal width of the last view, px. 0 when the renderer recorded no extent.
    pub internal_width: u32,
    /// Internal height of the last view, px.
    pub internal_height: u32,
    /// Why the internal size was chosen (`native`, `backing_scale`, ...).
    pub resolution_reason: &'static str,
    /// How the internal image reached the output (`TAAU`, `native`, ...).
    pub upscaler: &'static str,
}

impl OffscreenReport {
    /// One JSON object on a `showcase-offscreen` line.
    #[must_use]
    pub fn line(&self) -> String {
        format!(
            "showcase-offscreen {{\"width\":{},\"height\":{},\"warmup\":{},\"frames\":{},\"bound_mean_ms\":{:.3},\"bound_p50_ms\":{:.3},\"bound_p95_ms\":{:.3},\"fps\":{:.2},\"encode_mean_ms\":{:.3},\"wait_mean_ms\":{:.3},\"wait_p50_ms\":{:.3},\"wait_p95_ms\":{:.3},\"timer_mean_ms\":{:.3},\"adapter\":{},\"backend\":{},\"fallbacks\":{},\"internal_width\":{},\"internal_height\":{},\"resolution_reason\":{},\"upscaler\":{}}}",
            self.width,
            self.height,
            self.warmup,
            self.frames,
            self.bound.mean_ms,
            self.bound.p50_ms,
            self.bound.p95_ms,
            measure::implied_fps(self.bound.mean_ms),
            self.encode.mean_ms,
            self.wait.mean_ms,
            self.wait.p50_ms,
            self.wait.p95_ms,
            self.timer.mean_ms,
            json_string(&self.adapter),
            json_string(&self.backend),
            json_string(&self.fallbacks),
            self.internal_width,
            self.internal_height,
            json_string(self.resolution_reason),
            json_string(self.upscaler),
        )
    }
}

fn json_string(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Draws `warmup + frames` frames at `size` and returns the times of the last `frames`.
///
/// `eye` and `target` are the scene camera, world metres. Frame 0 keeps that pose; later
/// frames walk the orbit. The caller drops the app after this returns.
///
/// # Errors
/// The scene never becomes renderable, or a draw or GPU wait fails. The text names the frame.
pub fn run(
    app: &mut App,
    size: (u32, u32),
    warmup: u32,
    frames: u32,
    eye: [f32; 3],
    target: [f32; 3],
) -> Result<OffscreenReport, String> {
    if frames == 0 {
        return Err("offscreen measure needs at least one frame".to_string());
    }
    let total = warmup.saturating_add(frames);
    let mut frame = 0u32;
    let mut settled = 0u32;
    let mut bound = Vec::with_capacity(frames as usize);
    let mut encode = Vec::with_capacity(frames as usize);
    let mut wait = Vec::with_capacity(frames as usize);
    let mut timer = Vec::with_capacity(frames as usize);
    let (adapter, backend, fallbacks) = adapter_line(app);
    while frame < total {
        let _span = tracing::info_span!("showcase_offscreen_frame", frame).entered();
        let pose = measure::orbit_eye(eye, target, frame, total);
        place_camera(app.world_mut(), pose, target);
        app.update();
        match draw(app, size) {
            Ok(sample) => {
                if frame >= warmup {
                    bound.push(sample.bound_ms);
                    encode.push(sample.encode_ms);
                    wait.push(sample.wait_ms);
                    timer.push(sample.timer_ms);
                }
                frame += 1;
                if frame.is_multiple_of(60) {
                    eprintln!("showcase: offscreen frame {frame}/{total}");
                }
            }
            Err(DrawError::NotReady) => {
                settled += 1;
                if settled > SETTLE_LIMIT {
                    return Err(format!(
                        "offscreen measure: no renderable frame after {SETTLE_LIMIT} updates"
                    ));
                }
            }
            Err(DrawError::Failed(message)) => {
                return Err(format!("offscreen measure: frame {frame}: {message}"));
            }
        }
    }
    if let Some(device) = app.world().get_resource::<RenderDevice>()
        && let Err(error) = device.wait_idle()
    {
        return Err(format!("offscreen measure: wait for idle: {error}"));
    }
    let (internal_width, internal_height, resolution_reason, upscaler) = app
        .world()
        .get_resource::<RuntimeRenderer>()
        .and_then(|runtime| runtime.0.last_extent())
        .map(|extent| {
            (
                extent.internal.0,
                extent.internal.1,
                extent.resolution_reason,
                extent.upscaler,
            )
        })
        .unwrap_or((0, 0, "native", "native"));
    Ok(OffscreenReport {
        width: size.0,
        height: size.1,
        warmup,
        frames,
        bound: TimeStats::from_samples(&bound),
        encode: TimeStats::from_samples(&encode),
        wait: TimeStats::from_samples(&wait),
        timer: TimeStats::from_samples(&timer),
        adapter,
        backend,
        fallbacks,
        internal_width,
        internal_height,
        resolution_reason,
        upscaler,
    })
}

fn adapter_line(app: &App) -> (String, String, String) {
    let Some(device) = app.world().get_resource::<RenderDevice>() else {
        return ("none".to_string(), "none".to_string(), String::new());
    };
    let info = device.adapter.get_info();
    let backend = info.backend;
    let fallbacks = device
        .capabilities
        .fallback_notes()
        .iter()
        .map(|note| note.code)
        .collect::<Vec<_>>()
        .join(",");
    (info.name, format!("{backend:?}"), fallbacks)
}

fn place_camera(world: &mut World, eye: [f32; 3], target: [f32; 3]) {
    let eye = Vec3::new(eye[0], eye[1], eye[2]);
    let target = Vec3::new(target[0], target[1], target[2]);
    let rotation = look_rotation(eye, target);
    let mut query = world.query_filtered::<(&mut Transform, &mut GlobalTransform), With<Camera>>();
    for (mut transform, mut global) in query.iter_mut(world) {
        transform.translation = eye;
        transform.rotation = rotation;
        global.0 = transform.compute_affine();
    }
}

fn draw(app: &mut App, size: (u32, u32)) -> Result<Sample, DrawError> {
    let world = app.world_mut();
    if !world.contains_resource::<RenderDevice>()
        || !world.contains_resource::<RuntimeRenderer>()
        || !world.contains_resource::<ExtractedFrame>()
    {
        return Err(DrawError::NotReady);
    }
    world.resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
        let extracted = world.resource::<ExtractedFrame>();
        if !extracted.is_renderable() {
            return Err(DrawError::NotReady);
        }
        let device = world.resource::<RenderDevice>();
        if device.capabilities.timestamp_query && !runtime.0.gpu_timing_enabled() {
            runtime.0.set_gpu_timing(device, true);
        }
        let started = Instant::now();
        runtime
            .render_window_views_offscreen(device, extracted, size, None)
            .map_err(DrawError::Failed)?;
        let encoded = Instant::now();
        device
            .wait_idle()
            .map_err(|error| DrawError::Failed(error.to_string()))?;
        let done = Instant::now();
        let ms = |from: Instant, to: Instant| to.duration_since(from).as_secs_f64() * 1000.0;
        Ok(Sample {
            bound_ms: ms(started, done),
            encode_ms: ms(started, encoded),
            wait_ms: ms(encoded, done),
            timer_ms: f64::from(runtime.0.gpu_timings().frame_ms),
        })
    })
}
