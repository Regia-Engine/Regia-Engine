// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol live capture (`book/agents/live-capture.md`, ADR-15934):
//! `capture.start`, `capture.stop`, and `capture.status`.
//!
//! Coordinates three subsystems without stalling the render or audio threads:
//! - [`regia_render::LiveCaptureBridge`] owns the non-blocking GPU readback ring (optionally
//!   packing BT.709 I420 in a GPU compute shader before PCIe readback).
//! - [`regia_media::LiveCaptureSession`] owns the dedicated encoder thread, bounded frame queue,
//!   A/V interleaver, royalty-free codec enforcement (Spec 50 § 1, ADR-1593), and drop failure
//!   report.
//! - [`regia_audio::Audio`] supplies either the lock-free live final-mix stereo tap (hardware
//!   audio) or exact frame-locked offline mix renders (headless hosts).
//!
//! When `record_inputs: true` is requested, player-0 action values are recorded simultaneously
//! through [`regia_framework::input_recording::InputRecorder`] (with tick-0 and periodic world
//! keyframe snapshots when `DemoWorldPlugin` is installed) and saved atomically as a `.frec`
//! recording on `capture.stop` for deterministic higher-quality offline re-render via
//! `demo.play { path, start: "render_out" }` + `render.out_start`.
//!
//! `capture.stop` also writes the take record `<take stem>.take.json` beside the take, for failed
//! takes too ([`regia_media::take_record`]).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use regia_app::prelude::*;
use regia_audio::Audio;
use regia_framework::demo::{DemoHeader, DemoKeyframe, DemoRecording};
use regia_framework::demo_world::{DemoWorldConfig, world_demo_hash, world_demo_snapshot};
use regia_framework::input_recording::{FREC_EXTENSION, InputRecorder, RecorderMode, save_frec};
use regia_media::encode::{EncodeSettings, frame_time_ns};
use regia_media::live_capture::{
    DEFAULT_ENCODER_QUEUE_DEPTH, DropCause, LiveCaptureCodec, LiveCaptureConfig, LiveCaptureError,
    LiveCapturePacing, LiveCaptureProducer, LiveCaptureReport, LiveCaptureSession,
};
use regia_media::take_record::{
    TAKE_RECORD_VERSION, TakeColor, TakeInputRecording, TakeRecord, path_beside_record, take_record_path,
};
use regia_render::runtime::RuntimeRenderer;
use regia_render::{
    CapturePixelFormat, DEFAULT_RING_DEPTH, LiveCaptureBridge, LiveCaptureTargetConfig, LiveFrameSink,
    MAX_RING_DEPTH, MIN_RING_DEPTH, ReadbackDropKind, ReadbackFrameMeta, RenderDevice, RingStats,
};
use regia_scene::level::LevelManager;
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

/// Default capture width when neither parameters nor window specify a size.
const DEFAULT_WIDTH: u32 = 1920;
/// Default capture height when neither parameters nor window specify a size.
const DEFAULT_HEIGHT: u32 = 1080;
/// Default capture frame rate numerator.
const DEFAULT_FPS_NUM: u32 = 60;
/// Default capture frame rate denominator.
const DEFAULT_FPS_DEN: u32 = 1;
/// Default fixed steps between world keyframe snapshots when `record_inputs` is active with
/// `DemoWorldPlugin`.
const DEFAULT_KEYFRAME_INTERVAL: u32 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioCaptureMode {
    Disabled,
    LiveTap,
    OfflinePump,
}

impl AudioCaptureMode {
    const fn name(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::LiveTap => "live_tap",
            Self::OfflinePump => "offline_pump",
        }
    }
}

/// Facts of a take that are known only when it starts.
struct TakeStart {
    unix_ms: u64,
    project_id: String,
    scene: String,
    hud: bool,
}

struct ActiveInputRecording {
    path: PathBuf,
    header: DemoHeader,
    has_world_snapshots: bool,
    keyframes: Vec<DemoKeyframe>,
    next_keyframe: u64,
}

struct ActiveLiveCapture {
    session: LiveCaptureSession,
    audio_mode: AudioCaptureMode,
    audio_sample_rate: u32,
    fps_num: u32,
    fps_den: u32,
    pacing: LiveCapturePacing,
    offline_audio_frames_rendered: u64,
    frame_counter: Arc<AtomicU64>,
    last_end_ns: Arc<AtomicU64>,
    last_ring_stats: Arc<Mutex<Option<RingStats>>>,
    input_rec: Option<ActiveInputRecording>,
    take: TakeStart,
}

/// ECS resource owning the active live capture session and the last finished stop report.
#[derive(Resource, Default)]
pub(crate) struct LiveCaptureController {
    active: Option<ActiveLiveCapture>,
    last_report: Option<Value>,
}

struct AgentLiveFrameSink {
    producer: LiveCaptureProducer,
    width: u32,
    height: u32,
    pixel_format: CapturePixelFormat,
    fps_num: u32,
    fps_den: u32,
    nominal_frame_ns: u64,
    pacing: LiveCapturePacing,
    frame_counter: Arc<AtomicU64>,
    last_end_ns: Arc<AtomicU64>,
    last_ring_stats: Arc<Mutex<Option<RingStats>>>,
    start_instant: Option<Instant>,
    last_frame_instant: Option<Instant>,
}

impl LiveFrameSink for AgentLiveFrameSink {
    fn next_frame_meta(&mut self) -> Option<ReadbackFrameMeta> {
        let frame_index = self.frame_counter.fetch_add(1, Ordering::Relaxed);
        let pts_ns = match self.pacing {
            LiveCapturePacing::Fixed => frame_time_ns(frame_index, self.fps_num, self.fps_den),
            LiveCapturePacing::Realtime => {
                let now = Instant::now();
                let start = *self.start_instant.get_or_insert(now);
                let elapsed_ns =
                    i64::try_from(now.saturating_duration_since(start).as_nanos()).unwrap_or(i64::MAX);
                if let Some(prev) = self.last_frame_instant {
                    let gap_ns = now.saturating_duration_since(prev).as_nanos() as u64;
                    let threshold_ns = self.nominal_frame_ns.saturating_mul(3) / 2;
                    if self.nominal_frame_ns > 0 && gap_ns > threshold_ns {
                        let intervals = (gap_ns + self.nominal_frame_ns / 2) / self.nominal_frame_ns;
                        let missed = intervals.saturating_sub(1).max(1);
                        self.producer.record_pacing_drops(
                            missed,
                            frame_index,
                            elapsed_ns,
                            format!(
                                "frame interval {:.2} ms exceeded 1.5x target ({:.2} ms)",
                                gap_ns as f64 / 1_000_000.0,
                                self.nominal_frame_ns as f64 / 1_000_000.0
                            ),
                        );
                    }
                }
                self.last_frame_instant = Some(now);
                elapsed_ns
            }
        };
        let end_ns = (pts_ns.max(0) as u64).saturating_add(self.nominal_frame_ns);
        self.last_end_ns.store(end_ns, Ordering::Release);
        self.producer.note_frame_captured();
        Some(ReadbackFrameMeta {
            frame_index,
            pts_ns,
            width: self.width,
            height: self.height,
            pixel_format: self.pixel_format,
        })
    }

    fn on_frame(&mut self, frame: regia_render::CapturedFrame, pool: &Arc<regia_render::FrameBufferPool>) {
        let _ = self.producer.try_push_video(frame, Some(Arc::clone(pool)));
    }

    fn on_drop(&mut self, kind: ReadbackDropKind, frame_index: u64, pts_ns: i64, detail: String) {
        let cause = match kind {
            ReadbackDropKind::RingFull => DropCause::ReadbackRing,
            ReadbackDropKind::MapError | ReadbackDropKind::RenderError => DropCause::ReadbackError,
        };
        self.producer.record_drop(cause, frame_index, pts_ns, detail);
    }

    fn on_timing(&mut self, stats: RingStats, _tick_overhead_ms: f64) {
        let mut guard = self
            .last_ring_stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *guard = Some(stats);
    }
}

fn capture_error(code: &'static str, message: impl Into<String>, hint: impl Into<String>) -> RpcError {
    let jsonrpc = match code {
        "capture_not_running" => protocol::NOT_FOUND,
        "capture_no_renderer"
        | "capture_audio_unavailable"
        | "capture_inputs_unavailable"
        | "capture_encoder_unavailable" => protocol::UNSUPPORTED,
        "capture_io" | "capture_encoder_start" => protocol::INTERNAL_ERROR,
        _ => protocol::INVALID_PARAMS,
    };
    RpcError::new(jsonrpc, code, message, hint)
}

fn from_media_error(err: LiveCaptureError) -> RpcError {
    let hint = match err.code {
        "capture_codec_patented" => {
            "use a royalty-free codec: auto, raw_mkv, ffv1, vp9, av1_nvenc, or av1_sw"
        }
        "capture_container_unsupported" => "use a .mkv or .webm output path",
        "capture_encoder_unavailable" => {
            "install ffmpeg on PATH, use codec `raw_mkv`, or build with `media-encode` for `av1_sw`"
        }
        _ => "check capture.start parameters against book/agents/live-capture.md",
    };
    capture_error(err.code, err.message, hint)
}

fn parse_fps(params: &Value) -> Result<(u32, u32), RpcError> {
    let explicit_den = opt_u32(params, "fps_den")?;
    match params.get("fps") {
        None | Some(Value::Null) => Ok((DEFAULT_FPS_NUM, explicit_den.unwrap_or(DEFAULT_FPS_DEN))),
        Some(Value::Number(n)) => {
            let num = n.as_u64().and_then(|v| u32::try_from(v).ok()).ok_or_else(|| {
                capture_error(
                    "capture_bad_fps",
                    "`fps` must be a positive integer",
                    "pass e.g. fps: 60 (optional fps_den: 1)",
                )
            })?;
            Ok((num, explicit_den.unwrap_or(1)))
        }
        Some(Value::Array(pair)) if pair.len() == 2 => {
            let num = pair[0]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| {
                    capture_error(
                        "capture_bad_fps",
                        "`fps[0]` must be a positive integer",
                        "pass [num, den] e.g. [60000, 1001]",
                    )
                })?;
            let den = pair[1]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| {
                    capture_error(
                        "capture_bad_fps",
                        "`fps[1]` must be a positive integer",
                        "pass [num, den] e.g. [60000, 1001]",
                    )
                })?;
            Ok((num, den))
        }
        Some(_) => Err(capture_error(
            "capture_bad_fps",
            "`fps` must be a positive integer (with optional `fps_den`) or [num, den]",
            "pass e.g. fps: 60 or fps: 60000, fps_den: 1001",
        )),
    }
}

fn opt_u32(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| {
                RpcError::invalid_params(format!("`{key}` must be a non-negative 32-bit integer"))
            }),
    }
}

fn opt_u64(params: &Value, key: &str) -> Result<Option<u64>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a non-negative integer"))),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<Option<bool>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a boolean"))),
    }
}

fn opt_str<'a>(params: &'a Value, key: &str) -> Result<Option<&'a str>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| RpcError::invalid_params(format!("`{key}` must be a string"))),
    }
}

fn infer_default_size(world: &mut World) -> (u32, u32) {
    let mut query = world.query_filtered::<&regia_platform::Window, With<regia_platform::PrimaryWindow>>();
    if let Ok(window) = query.single(world) {
        let w = window.physical_size.0 & !1;
        let h = window.physical_size.1 & !1;
        if w >= 16 && h >= 16 {
            return (w, h);
        }
    }
    (DEFAULT_WIDTH, DEFAULT_HEIGHT)
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn capture_world_keyframe(world: &World, tick: u64) -> DemoKeyframe {
    let snapshot = match world_demo_snapshot(world) {
        Ok(bytes) => bytes,
        Err(err) => {
            tracing::warn!(
                target: "regia_agent",
                tick,
                "live capture world snapshot unavailable: {err}"
            );
            Vec::new()
        }
    };
    DemoKeyframe {
        tick,
        state_hash: world_demo_hash(world),
        snapshot_hex: encode_hex(&snapshot),
    }
}

/// `[project] id` of the running project's manifest; empty for an app without one.
fn running_project_id(world: &World) -> String {
    let read = || {
        let root = crate::render_out::out_root(world)?;
        let text = std::fs::read_to_string(regia_core::brand::project_manifest(&root)?).ok()?;
        let manifest = toml::from_str::<toml::Value>(&text).ok()?;
        Some(manifest.get("project")?.get("id")?.as_str()?.to_owned())
    };
    read().unwrap_or_default()
}

/// The current level's id, else the level named by `capture.start`, else empty.
fn running_scene(world: &World, input_level: &str) -> String {
    world
        .get_resource::<LevelManager>()
        .and_then(LevelManager::current)
        .map_or_else(|| input_level.to_owned(), |level| level.to_string())
}

fn default_input_path(output_path: &Path) -> PathBuf {
    output_path.with_extension(FREC_EXTENSION)
}

/// `capture.start`: starts a real-time live video + audio capture session (ADR-15934).
pub(crate) fn start(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if world
        .get_resource::<LiveCaptureController>()
        .is_some_and(|c| c.active.is_some())
    {
        return Err(capture_error(
            "capture_already_running",
            "live capture is already running",
            "call capture.stop before starting another take",
        ));
    }
    if !world.contains_resource::<LiveCaptureBridge>() || !world.contains_resource::<RuntimeRenderer>() {
        return Err(capture_error(
            "capture_no_renderer",
            "capture.start requires a renderer (RuntimeRenderer and LiveCaptureBridge)",
            "add RenderPlugin to the app before calling capture.start",
        ));
    }
    if world.get_resource::<RenderDevice>().is_none()
        && let Some(disabled) = world.get_resource::<crate::seeing::GpuDisabled>()
    {
        return Err(disabled.error());
    }

    let raw_out = opt_str(params, "out")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::invalid_params("`out` (output .mkv or .webm path) is required"))?;
    let confined_out = crate::render_out::confine_path(world, "out", Path::new(raw_out))?;

    let (default_w, default_h) = infer_default_size(world);
    let width = opt_u32(params, "width")?.unwrap_or(default_w);
    let height = opt_u32(params, "height")?.unwrap_or(default_h);
    let (fps_num, fps_den) = parse_fps(params)?;

    let codec_name = opt_str(params, "codec")?.unwrap_or("auto");
    let codec = LiveCaptureCodec::parse(codec_name).map_err(from_media_error)?;

    let pacing_name = opt_str(params, "pacing")?.unwrap_or("realtime");
    let pacing = LiveCapturePacing::parse(pacing_name).ok_or_else(|| {
        capture_error(
            "capture_bad_pacing",
            format!("unknown pacing `{pacing_name}` (expected `realtime` or `fixed`)"),
            "pass pacing: \"realtime\" or \"fixed\"",
        )
    })?;

    let ring_depth = opt_u32(params, "ring_depth")?.map_or(DEFAULT_RING_DEPTH, |v| v as usize);
    if !(MIN_RING_DEPTH..=MAX_RING_DEPTH).contains(&ring_depth) {
        return Err(capture_error(
            "capture_bad_ring_depth",
            format!("ring_depth {ring_depth} is outside {MIN_RING_DEPTH}..={MAX_RING_DEPTH}"),
            "choose a ring_depth between 2 and 16 (4 is the default)",
        ));
    }
    let queue_depth = opt_u32(params, "queue_depth")?.map_or(DEFAULT_ENCODER_QUEUE_DEPTH, |v| v as usize);
    let fail_on_drop = opt_bool(params, "fail_on_drop")?.unwrap_or(true);
    let hud = opt_bool(params, "hud")?.unwrap_or(true);
    let gpu_i420 = opt_bool(params, "gpu_i420")?.unwrap_or(true);

    let has_audio = world.contains_resource::<Audio>();
    let audio_requested = match opt_bool(params, "audio")? {
        Some(true) => {
            if !has_audio {
                return Err(capture_error(
                    "capture_audio_unavailable",
                    "capture.start requested audio: true, but no Audio resource is installed",
                    "add AudioPlugin or pass audio: false",
                ));
            }
            true
        }
        Some(false) => false,
        None => has_audio,
    };

    let (audio_mode, audio_sample_rate) = if audio_requested {
        let audio = world.resource::<Audio>();
        let rate = audio.live_capture_sample_rate();
        let mode = if audio.is_headless() {
            AudioCaptureMode::OfflinePump
        } else {
            AudioCaptureMode::LiveTap
        };
        (mode, rate)
    } else {
        (AudioCaptureMode::Disabled, 48_000)
    };

    let record_inputs = opt_bool(params, "record_inputs")?.unwrap_or(false);
    let input_seed = opt_u64(params, "input_seed")?.unwrap_or(0);
    let input_level = opt_str(params, "input_level")?.unwrap_or("").to_string();
    let input_keyframe_interval =
        opt_u32(params, "input_keyframe_interval")?.unwrap_or(DEFAULT_KEYFRAME_INTERVAL);
    let input_actions = match params.get("input_actions") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) => Some(
            arr.iter()
                .map(|v| v.as_str().map(str::to_string))
                .collect::<Option<Vec<String>>>()
                .ok_or_else(|| RpcError::invalid_params("`input_actions` must be an array of strings"))?,
        ),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`input_actions` must be an array of strings",
            ));
        }
    };

    let requested_input_path = if record_inputs {
        let Some(recorder) = world.get_resource::<InputRecorder>() else {
            return Err(capture_error(
                "capture_inputs_unavailable",
                "record_inputs: true requires InputRecorder in this world",
                "add InputRecordingPlugin (or DemoWorldPlugin for keyframe snapshots)",
            ));
        };
        if recorder.mode != RecorderMode::Idle {
            return Err(capture_error(
                "capture_inputs_busy",
                "InputRecorder is already recording or playing",
                "stop any active demo/input recording before starting capture with record_inputs",
            ));
        }
        match opt_str(params, "input_path")? {
            Some(raw) => {
                let confined = crate::render_out::confine_path(world, "input_path", Path::new(raw))?;
                let ok_ext = confined
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e == FREC_EXTENSION || e == regia_framework::demo::DEMO_EXTENSION);
                if !ok_ext {
                    return Err(capture_error(
                        "capture_bad_params",
                        format!("input_path `{raw}` must end in .frec or .regiademo"),
                        "pass a .frec or .regiademo path, or omit input_path to derive from `out`",
                    ));
                }
                Some(confined)
            }
            None => None,
        }
    } else {
        None
    };

    // Lazily open a headless GPU device when running under `RenderPlugin { headless: true }`.
    if !world.contains_resource::<RenderDevice>() {
        let device = crate::seeing::headless_render_device().map_err(|err| {
            capture_error(
                "capture_no_renderer",
                format!("failed to open headless GPU device for live capture: {err}"),
                "ensure a Vulkan/Metal/DX12 adapter (or lavapipe) is available",
            )
        })?;
        world.insert_resource(device);
    }

    // The session creates the output file, so a size the GPU cannot copy is refused first: a
    // refused start must leave an earlier recording at that path alone.
    let limit = world
        .resource::<RenderDevice>()
        .device
        .limits()
        .max_texture_dimension_2d;
    if width > limit || height > limit {
        return Err(capture_error(
            "capture_bad_size",
            format!("capture size {width}x{height} is outside 1..={limit}"),
            "choose even capture dimensions within the GPU 2D texture limit",
        ));
    }

    let session = LiveCaptureSession::start(LiveCaptureConfig {
        output_path: confined_out,
        width,
        height,
        fps_num,
        fps_den,
        codec,
        audio: audio_requested,
        audio_sample_rate,
        queue_depth,
        pacing,
        fail_on_drop,
        encode_settings: EncodeSettings::default(),
    })
    .map_err(from_media_error)?;

    let Some(producer) = session.producer() else {
        return Err(capture_error(
            "capture_encoder_start",
            "live capture session could not create video producer",
            "retry capture.start",
        ));
    };

    // Enable live audio tap right before attaching the video readback sink.
    if audio_mode == AudioCaptureMode::LiveTap
        && let Some(audio) = world.get_resource::<Audio>()
    {
        audio.set_live_capture_tap(true);
    }

    let take = TakeStart {
        unix_ms: crate::safety::unix_ms_now(),
        project_id: running_project_id(world),
        scene: running_scene(world, &input_level),
        hud,
    };

    // Start synchronous input recording (and capture tick-0 world snapshot when DemoWorldPlugin is
    // installed) before this frame's FixedUpdate runs.
    let input_rec = if record_inputs {
        let input_path = requested_input_path.unwrap_or_else(|| default_input_path(session.output_path()));
        let tick_rate_hz = world.get_resource::<FixedTime>().map_or(fps_num.max(1), |ft| {
            let secs = ft.step().as_secs_f64();
            if secs > 0.0 {
                (1.0_f64 / secs).round().max(1.0) as u32
            } else {
                fps_num.max(1)
            }
        });
        let has_world_snapshots = world.contains_resource::<DemoWorldConfig>();
        let keyframes = if has_world_snapshots {
            vec![capture_world_keyframe(world, 0)]
        } else {
            Vec::new()
        };
        if let Some(mut recorder) = world.remove_resource::<InputRecorder>() {
            match input_actions {
                Some(actions) => recorder.record_with(input_seed, actions),
                None => recorder.record(world, input_seed),
            }
            world.insert_resource(recorder);
        }
        let header = DemoHeader::new(
            input_level,
            input_seed,
            tick_rate_hz,
            if has_world_snapshots {
                input_keyframe_interval
            } else {
                0
            },
        );
        Some(ActiveInputRecording {
            path: input_path,
            header,
            has_world_snapshots,
            keyframes,
            next_keyframe: u64::from(input_keyframe_interval),
        })
    } else {
        None
    };

    let pixel_format = if gpu_i420 {
        CapturePixelFormat::I420
    } else {
        CapturePixelFormat::Rgba8
    };
    let frame_counter = Arc::new(AtomicU64::new(0));
    let last_end_ns = Arc::new(AtomicU64::new(0));
    let last_ring_stats = Arc::new(Mutex::new(None));
    let nominal_frame_ns = (u64::from(fps_den) * 1_000_000_000) / u64::from(fps_num.max(1));

    let sink = AgentLiveFrameSink {
        producer,
        width,
        height,
        pixel_format,
        fps_num,
        fps_den,
        nominal_frame_ns,
        pacing,
        frame_counter: Arc::clone(&frame_counter),
        last_end_ns: Arc::clone(&last_end_ns),
        last_ring_stats: Arc::clone(&last_ring_stats),
        start_instant: None,
        last_frame_instant: None,
    };

    let target_config = LiveCaptureTargetConfig {
        width,
        height,
        hud,
        pixel_format,
        ring_depth,
    };
    let device = world.get_resource::<RenderDevice>().cloned();
    if let Some(device) = device.as_ref() {
        if let Err(err) =
            world
                .resource_mut::<LiveCaptureBridge>()
                .start_prepared(device, target_config, Box::new(sink))
        {
            if audio_mode == AudioCaptureMode::LiveTap
                && let Some(audio) = world.get_resource::<Audio>()
            {
                audio.set_live_capture_tap(false);
            }
            let _ = session.stop(None);
            if input_rec.is_some()
                && let Some(mut recorder) = world.get_resource_mut::<InputRecorder>()
            {
                recorder.stop();
            }
            return Err(capture_error(
                "capture_bad_size",
                err,
                "choose even capture dimensions within the GPU 2D texture limit",
            ));
        }
    } else {
        world
            .resource_mut::<LiveCaptureBridge>()
            .start(target_config, Box::new(sink));
    }

    let snap = session.status();
    let input_json = input_rec.as_ref().map(|ir| {
        let actions = world
            .get_resource::<InputRecorder>()
            .map(|r| r.recording.actions.clone())
            .unwrap_or_default();
        json!({
            "enabled": true,
            "path": ir.path.display().to_string(),
            "has_world_snapshots": ir.has_world_snapshots,
            "actions": actions,
            "seed": ir.header.seed,
            "tick_rate_hz": ir.header.tick_rate_hz,
        })
    });

    let mut controller = world.get_resource_or_insert_with(LiveCaptureController::default);
    controller.active = Some(ActiveLiveCapture {
        session,
        audio_mode,
        audio_sample_rate,
        fps_num,
        fps_den,
        pacing,
        offline_audio_frames_rendered: 0,
        frame_counter,
        last_end_ns,
        last_ring_stats,
        input_rec,
        take,
    });

    Ok(json!({
        "state": "recording",
        "path": snap.path,
        "codec": snap.codec,
        "container": snap.container,
        "backend": snap.backend,
        "audio": audio_requested,
        "audio_codec": snap.audio_codec,
        "audio_mode": audio_mode.name(),
        "audio_sample_rate": snap.audio_sample_rate,
        "width": snap.width,
        "height": snap.height,
        "fps_num": snap.fps_num,
        "fps_den": snap.fps_den,
        "pacing": snap.pacing,
        "ring_depth": ring_depth,
        "queue_depth": queue_depth,
        "gpu_i420": gpu_i420,
        "fail_on_drop": fail_on_drop,
        "input_recording": input_json,
    }))
}

/// `capture.status`: returns active capture progress or the last completed capture report.
pub(crate) fn status(world: &mut World) -> Result<Value, RpcError> {
    let recorded_steps = world
        .get_resource::<InputRecorder>()
        .map_or(0, |r| r.recording.len() as u64);
    let Some(controller) = world.get_resource::<LiveCaptureController>() else {
        return Ok(json!({
            "state": "idle",
            "active": false,
            "last_report": null,
        }));
    };
    let Some(active) = controller.active.as_ref() else {
        let state = controller
            .last_report
            .as_ref()
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("idle");
        return Ok(json!({
            "state": state,
            "active": false,
            "last_report": controller.last_report,
        }));
    };
    let snap = active.session.status();
    let ring = active
        .last_ring_stats
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .or_else(|| {
            world
                .get_resource::<LiveCaptureBridge>()
                .and_then(LiveCaptureBridge::ring_stats)
        })
        .unwrap_or_default();
    let denom = ring.enqueued.max(1) as f64;
    let capture_cpu_ms_avg = (ring.cpu_drain_ms_total + ring.cpu_enqueue_ms_total) / denom;
    let input_json = active.input_rec.as_ref().map(|ir| {
        json!({
            "enabled": true,
            "path": ir.path.display().to_string(),
            "has_world_snapshots": ir.has_world_snapshots,
            "steps": recorded_steps,
            "keyframes": ir.keyframes.len(),
            "tick_rate_hz": ir.header.tick_rate_hz,
        })
    });
    Ok(json!({
        "state": "recording",
        "active": true,
        "path": snap.path,
        "codec": snap.codec,
        "container": snap.container,
        "backend": snap.backend,
        "audio_codec": snap.audio_codec,
        "audio_mode": active.audio_mode.name(),
        "width": snap.width,
        "height": snap.height,
        "fps_num": snap.fps_num,
        "fps_den": snap.fps_den,
        "pacing": snap.pacing,
        "frames_captured": snap.frames_captured,
        "frames_encoded": snap.frames_encoded,
        "dropped_frames": snap.dropped_frames,
        "drops": snap.drops,
        "ring_depth": ring.ring_depth,
        "ring_in_flight": ring.in_flight,
        "ring_peak": ring.in_flight_peak,
        "gpu_i420_active": ring.gpu_i420_active,
        "capture_cpu_ms_avg": capture_cpu_ms_avg,
        "capture_cpu_ms_max": ring.cpu_overhead_ms_max,
        "encoder_queue_depth": snap.encoder_queue_depth,
        "encoder_queue_peak": snap.encoder_queue_peak,
        "encoder_queue_capacity": snap.encoder_queue_capacity,
        "audio_samples_captured": snap.audio_samples_captured,
        "audio_sample_rate": snap.audio_sample_rate,
        "av_sync_offset_ms": snap.av_sync_offset_ms,
        "max_av_sync_offset_ms": snap.max_av_sync_offset_ms,
        "encode_ms_avg": snap.encode_ms_avg,
        "encode_ms_max": snap.encode_ms_max,
        "bytes_written": snap.bytes_written,
        "duration_ms": snap.duration_ms,
        "encoder_error": snap.encoder_error,
        "input_recording": input_json,
    }))
}

/// `capture.stop`: flushes the GPU readback ring, drains final audio, saves any `.frec` input
/// recording, joins the encoder thread, writes the take record, and returns the final report
/// (including a hard failure report if any frames or audio samples were dropped).
///
/// An input recording that cannot be saved is returned as an error, after the take is finished and
/// its record (with `status: "failed"`) is written.
pub(crate) fn stop(world: &mut World) -> Result<Value, RpcError> {
    let active = world
        .get_resource_mut::<LiveCaptureController>()
        .and_then(|mut c| c.active.take())
        .ok_or_else(|| {
            capture_error(
                "capture_not_running",
                "no live capture is running",
                "call capture.start before capture.stop",
            )
        })?;

    // 1. Flush all in-flight GPU readback slots in FIFO order and drop the render sink (which
    //    drops the cloned video producer channel handle so the encoder thread can finish cleanly).
    let device = world.get_resource::<RenderDevice>().cloned();
    let ring_stats = world
        .get_resource_mut::<LiveCaptureBridge>()
        .and_then(|mut bridge| bridge.stop_and_flush(device.as_ref()))
        .or_else(|| {
            *active
                .last_ring_stats
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        });

    // 2. Drain any final audio samples into the encoder thread before closing channels.
    let mut active = active;
    drain_audio_for_capture(world, &mut active, true);
    if active.audio_mode == AudioCaptureMode::LiveTap
        && let Some(audio) = world.get_resource::<Audio>()
    {
        audio.set_live_capture_tap(false);
    }

    // 3. Finalize and atomically save simultaneous `.frec` input recording, if active.
    let input = active
        .input_rec
        .take()
        .map(|input_rec| finish_input_recording(world, input_rec))
        .transpose();

    // 4. Close queues, join encoder thread, finalize container atomically, build report.
    let audio_mode = active.audio_mode;
    let output = active.session.output_path().to_path_buf();
    let mut report = active.session.stop(ring_stats);
    let (input, input_error) = match input {
        Ok(input) => (input, None),
        Err(err) => {
            report.ok = false;
            report.status = "failed".to_owned();
            report.error_code.get_or_insert_with(|| "capture_io".to_owned());
            (None, Some(err))
        }
    };

    // 5. Describe the finished files in the take record beside them.
    let record = write_take_record(&output, &active.take, &report, audio_mode, input.as_ref());
    if let Err(err) = &record {
        tracing::warn!(target: "regia_agent", "take record not written: {err}");
    }
    let json_report = format_report(&report, audio_mode, input.map(|i| i.json), &record);

    let mut controller = world.get_resource_or_insert_with(LiveCaptureController::default);
    controller.last_report = Some(json_report.clone());
    input_error.map_or(Ok(json_report), Err)
}

/// SHA-256 (lowercase hex) and size of the file at `path`.
fn hash_file(path: &Path) -> std::io::Result<(String, u64)> {
    let (digest, bytes) = regia_update::digest::sha256_reader(std::fs::File::open(path)?)?;
    Ok((encode_hex(&digest), bytes))
}

/// Writes the take record of a finished take and returns its path.
///
/// The encoder writes to a temporary file and renames it only on success, so after an encoder
/// error the file at `output` (if any) belongs to an earlier take and is not hashed.
#[tracing::instrument(skip_all, target = "regia_agent", name = "take_record_write")]
fn write_take_record(
    output: &Path,
    take: &TakeStart,
    report: &LiveCaptureReport,
    audio_mode: AudioCaptureMode,
    input: Option<&SavedInputRecording>,
) -> Result<PathBuf, String> {
    let snap = &report.stats;
    let path = take_record_path(output);
    let (sha256, bytes) = if snap.encoder_error.is_some() {
        (String::new(), 0)
    } else {
        hash_file(output).map_err(|e| format!("{}: {e}", output.display()))?
    };
    let input_recording = input
        .map(|input| {
            let (sha256, _) = hash_file(&input.path).map_err(|e| format!("{}: {e}", input.path.display()))?;
            Ok::<_, String>(TakeInputRecording {
                path: path_beside_record(&path, &input.path),
                sha256,
                ..input.facts.clone()
            })
        })
        .transpose()?;
    let audio = audio_mode != AudioCaptureMode::Disabled;
    let record = TakeRecord {
        record_version: TAKE_RECORD_VERSION,
        engine_version: env!("CARGO_PKG_VERSION").to_owned(),
        project_id: take.project_id.clone(),
        scene: take.scene.clone(),
        started_utc: crate::review::rfc3339_from_unix_ms(take.unix_ms),
        duration_ms: snap.duration_ms,
        path: path_beside_record(&path, output),
        bytes,
        sha256,
        status: report.status.clone(),
        error_code: report.error_code.clone(),
        container: snap.container.clone(),
        codec: snap.codec.clone(),
        backend: snap.backend.clone(),
        width: snap.width,
        height: snap.height,
        fps_num: snap.fps_num,
        fps_den: snap.fps_den,
        pacing: snap.pacing.clone(),
        color: TakeColor::srgb_bt709_limited(),
        hud: take.hud,
        frames_captured: snap.frames_captured,
        frames_encoded: snap.frames_encoded,
        dropped_frames: snap.dropped_frames,
        drops: snap.drops,
        failure_report: report.failure_report.clone(),
        audio,
        audio_codec: snap.audio_codec.clone(),
        audio_mode: audio_mode.name().to_owned(),
        audio_sample_rate: snap.audio_sample_rate,
        audio_channels: if audio { 2 } else { 0 },
        av_sync_offset_ms: snap.av_sync_offset_ms,
        max_av_sync_offset_ms: snap.max_av_sync_offset_ms,
        input_recording,
    };
    let text = record.to_json().map_err(|e| e.to_string())?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    crate::review::write_atomic(&path, text.as_bytes()).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// A saved input recording: the reply's `input_recording` object, the file, and the record's facts
/// about it (`path` and `sha256` are filled in when the record is written).
struct SavedInputRecording {
    json: Value,
    path: PathBuf,
    facts: TakeInputRecording,
}

fn finish_input_recording(
    world: &mut World,
    mut rec: ActiveInputRecording,
) -> Result<SavedInputRecording, RpcError> {
    let input = {
        let Some(mut recorder) = world.get_resource_mut::<InputRecorder>() else {
            return Err(capture_error(
                "capture_inputs_unavailable",
                "InputRecorder disappeared during capture",
                "keep InputRecordingPlugin installed until capture.stop",
            ));
        };
        recorder.stop();
        recorder.recording.clone()
    };
    let steps = input.len() as u64;
    if rec.has_world_snapshots && rec.keyframes.last().is_none_or(|k| k.tick != steps) {
        rec.keyframes.push(capture_world_keyframe(world, steps));
    }
    rec.header
        .mark_nondeterministic(&regia_framework::session_determinism::session_tags(world));
    let mut demo = DemoRecording::from_input_recording(rec.header, &input);
    demo.keyframes = rec.keyframes;

    if let Some(parent) = rec.path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(|e| {
            capture_error(
                "capture_io",
                format!("{}: {e}", parent.display()),
                "check output directory permissions",
            )
        })?;
    }
    let saved = if rec.path.extension().is_some_and(|ext| ext == FREC_EXTENSION) {
        save_frec(&demo, &rec.path)
    } else {
        demo.save(&rec.path)
    };
    if let Err(err) = saved {
        return Err(capture_error(
            "capture_io",
            format!("failed to save input recording {}: {err}", rec.path.display()),
            "check disk space and output path permissions",
        ));
    }
    Ok(SavedInputRecording {
        json: json!({
            "enabled": true,
            "path": rec.path.display().to_string(),
            "has_world_snapshots": rec.has_world_snapshots,
            "steps": steps,
            "keyframes": demo.keyframes.len(),
            "actions": demo.actions,
            "seed": demo.header.seed,
            "tick_rate_hz": demo.header.tick_rate_hz,
        }),
        facts: TakeInputRecording {
            path: String::new(),
            sha256: String::new(),
            steps,
            tick_rate_hz: demo.header.tick_rate_hz,
            seed: demo.header.seed,
            has_world_snapshots: rec.has_world_snapshots,
        },
        path: rec.path,
    })
}

fn format_report(
    report: &LiveCaptureReport,
    audio_mode: AudioCaptureMode,
    input_recording: Option<Value>,
    take_record: &Result<PathBuf, String>,
) -> Value {
    let snap = &report.stats;
    json!({
        "ok": report.ok,
        "status": report.status,
        "error_code": report.error_code,
        "path": snap.path,
        "codec": snap.codec,
        "container": snap.container,
        "backend": snap.backend,
        "audio_codec": snap.audio_codec,
        "audio_mode": audio_mode.name(),
        "width": snap.width,
        "height": snap.height,
        "fps_num": snap.fps_num,
        "fps_den": snap.fps_den,
        "pacing": snap.pacing,
        "frames_captured": snap.frames_captured,
        "frames_encoded": snap.frames_encoded,
        "dropped_frames": snap.dropped_frames,
        "drops": snap.drops,
        "ring_depth": report.ring_depth,
        "ring_peak": report.ring_peak,
        "capture_cpu_ms_avg": report.capture_cpu_ms_avg,
        "capture_cpu_ms_max": report.capture_cpu_ms_max,
        "encoder_queue_peak": snap.encoder_queue_peak,
        "audio_samples_captured": snap.audio_samples_captured,
        "audio_sample_rate": snap.audio_sample_rate,
        "av_sync_offset_ms": snap.av_sync_offset_ms,
        "max_av_sync_offset_ms": snap.max_av_sync_offset_ms,
        "encode_ms_avg": snap.encode_ms_avg,
        "encode_ms_max": snap.encode_ms_max,
        "bytes_written": snap.bytes_written,
        "duration_ms": snap.duration_ms,
        "failure_report": report.failure_report,
        "input_recording": input_recording,
        "take_record": take_record.as_ref().ok().map(|p| p.display().to_string()),
        "take_record_error": take_record.as_ref().err(),
    })
}

fn drain_audio_for_capture(world: &mut World, active: &mut ActiveLiveCapture, _final_drain: bool) {
    let frames_so_far = active.frame_counter.load(Ordering::Relaxed);
    let last_frame_index = frames_so_far.saturating_sub(1);
    let pts_ns = frame_time_ns(last_frame_index, active.fps_num, active.fps_den);
    match active.audio_mode {
        AudioCaptureMode::Disabled => {}
        AudioCaptureMode::LiveTap => {
            if let Some(audio) = world.get_resource::<Audio>() {
                let mut samples = Vec::new();
                if let Some(batch) = audio.drain_live_capture_audio(&mut samples) {
                    active.session.push_audio(
                        batch.sample_rate,
                        samples,
                        batch.dropped_frames,
                        last_frame_index,
                        pts_ns,
                    );
                }
            }
        }
        AudioCaptureMode::OfflinePump => {
            let target_frames = match active.pacing {
                LiveCapturePacing::Fixed => {
                    ((u128::from(frames_so_far)
                        * u128::from(active.fps_den)
                        * u128::from(active.audio_sample_rate))
                        / u128::from(active.fps_num.max(1))) as u64
                }
                LiveCapturePacing::Realtime => {
                    let end_ns = active.last_end_ns.load(Ordering::Acquire);
                    ((u128::from(end_ns) * u128::from(active.audio_sample_rate)) / 1_000_000_000) as u64
                }
            };
            if target_frames > active.offline_audio_frames_rendered
                && let Some(mut audio) = world.get_resource_mut::<Audio>()
            {
                // Flush one-shots queued during this frame's Update before rendering this frame's
                // audio slice so sounds triggered on frame k align with video frame k (0-frame lag).
                audio.drain();
                let want = (target_frames - active.offline_audio_frames_rendered) as usize;
                match audio.render_offline(want) {
                    Ok(samples) => {
                        active.offline_audio_frames_rendered = target_frames;
                        active.session.push_audio(
                            active.audio_sample_rate,
                            samples,
                            0,
                            last_frame_index,
                            pts_ns,
                        );
                    }
                    Err(err) => {
                        tracing::warn!(
                            target: "regia_agent",
                            "live capture offline audio pump failed: {err}"
                        );
                        active.session.push_audio(
                            active.audio_sample_rate,
                            Vec::new(),
                            want as u64,
                            last_frame_index,
                            pts_ns,
                        );
                    }
                }
            }
        }
    }
}

/// `Last` system: drains live audio mix (or pumps headless offline audio in lockstep with
/// captured video frames) and captures periodic demo keyframes while live capture is running.
#[tracing::instrument(skip_all, target = "regia_agent", name = "live_capture_advance")]
pub(crate) fn advance_live_capture(world: &mut World) {
    let Some(mut active) = world
        .get_resource_mut::<LiveCaptureController>()
        .and_then(|mut c| c.active.take())
    else {
        return;
    };

    drain_audio_for_capture(world, &mut active, false);

    if let Some(input_rec) = active.input_rec.as_mut()
        && input_rec.has_world_snapshots
        && input_rec.header.keyframe_interval > 0
        && let Some(recorded) = world
            .get_resource::<InputRecorder>()
            .map(|r| r.recording.len() as u64)
    {
        let interval = u64::from(input_rec.header.keyframe_interval);
        if recorded >= input_rec.next_keyframe
            && input_rec.keyframes.last().is_none_or(|k| k.tick != recorded)
        {
            input_rec.keyframes.push(capture_world_keyframe(world, recorded));
            while input_rec.next_keyframe <= recorded {
                input_rec.next_keyframe = input_rec.next_keyframe.saturating_add(interval);
            }
        }
    }

    if let Some(mut controller) = world.get_resource_mut::<LiveCaptureController>() {
        controller.active = Some(active);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_of(err: &RpcError) -> Option<&str> {
        err.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
    }

    #[test]
    fn idle_status_and_stop_without_active_session() {
        let mut world = World::new();
        let st = status(&mut world).expect("idle status");
        assert_eq!(st["state"], "idle");
        assert_eq!(st["active"], false);

        let err = stop(&mut world).expect_err("stop when idle fails");
        assert_eq!(code_of(&err), Some("capture_not_running"));
    }

    #[test]
    fn start_without_renderer_reports_capture_no_renderer() {
        let mut world = World::new();
        let err = start(&mut world, &json!({ "out": "take.mkv" })).expect_err("no renderer");
        assert_eq!(code_of(&err), Some("capture_no_renderer"));
    }

    #[test]
    fn dropped_frame_report_marks_hard_failure_and_preserves_diagnostics() {
        let dir = regia_test_utils::unique_temp_dir("agent-capture-drop-unit");
        let out = dir.join("drop.mkv");
        let session = LiveCaptureSession::start(LiveCaptureConfig {
            output_path: out,
            width: 32,
            height: 32,
            fps_num: 60,
            fps_den: 1,
            codec: LiveCaptureCodec::RawMkv,
            audio: false,
            audio_sample_rate: 48_000,
            queue_depth: 4,
            pacing: LiveCapturePacing::Fixed,
            fail_on_drop: true,
            encode_settings: EncodeSettings::default(),
        })
        .expect("start session");
        session.record_drop(
            DropCause::ReadbackRing,
            5,
            83_333_333,
            "simulated ring full".into(),
        );
        let mut world = World::new();
        world.insert_resource(LiveCaptureController {
            active: Some(ActiveLiveCapture {
                session,
                audio_mode: AudioCaptureMode::Disabled,
                audio_sample_rate: 48_000,
                fps_num: 60,
                fps_den: 1,
                pacing: LiveCapturePacing::Fixed,
                offline_audio_frames_rendered: 0,
                frame_counter: Arc::new(AtomicU64::new(6)),
                last_end_ns: Arc::new(AtomicU64::new(100_000_000)),
                last_ring_stats: Arc::new(Mutex::new(None)),
                input_rec: None,
                take: TakeStart {
                    unix_ms: 1_000,
                    project_id: String::new(),
                    scene: "docks".to_owned(),
                    hud: true,
                },
            }),
            last_report: None,
        });

        let stopped = stop(&mut world).expect("stop returns report");
        assert_eq!(stopped["ok"], false);
        assert_eq!(stopped["status"], "failed");
        assert_eq!(stopped["error_code"], "capture_frames_dropped");
        assert_eq!(stopped["dropped_frames"], 1);
        assert_eq!(stopped["drops"]["readback_ring"], 1);
        assert_eq!(stopped["failure_report"]["code"], "capture_frames_dropped");
        assert_eq!(
            stopped["failure_report"]["events"].as_array().map(Vec::len),
            Some(1)
        );

        // The record of the failed take carries the same diagnostics.
        let record_path = dir.join("drop.take.json");
        assert_eq!(stopped["take_record"], record_path.display().to_string());
        assert!(stopped["take_record_error"].is_null());
        let record =
            TakeRecord::from_json(&std::fs::read(&record_path).expect("take record")).expect("valid record");
        assert_eq!(record.status, "failed");
        assert_eq!(record.error_code.as_deref(), Some("capture_frames_dropped"));
        assert_eq!(record.drops.readback_ring, 1);
        assert_eq!(
            json!(record.failure_report),
            stopped["failure_report"],
            "record and reply report the same failure"
        );
        assert_eq!(
            (record.started_utc.as_str(), record.scene.as_str(), record.hud),
            ("1970-01-01T00:00:01Z", "docks", true)
        );

        // Subsequent capture.status preserves last_report so agents can inspect failure after stop.
        let after = status(&mut world).expect("status after stop");
        assert_eq!(after["active"], false);
        assert_eq!(after["state"], "failed");
        assert_eq!(after["last_report"]["error_code"], "capture_frames_dropped");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
