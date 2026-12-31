// SPDX-License-Identifier: MPL-2.0
//! Real-time live capture encoder pipeline: bounded frame queue, dedicated encoder thread,
//! streaming Matroska/WebM A/V interleaver, royalty-free codec enforcement (Spec 50 § 1,
//! ADR-1593), drop counter and hard failure report (ADR-15934).
//!
//! Video frames arrive from [`regia_render::AsyncReadbackRing`] on the render thread through a
//! non-blocking bounded channel and return their pixel buffers to [`regia_render::FrameBufferPool`]
//! as soon as encoded, so steady-state capture performs zero per-frame allocations and never
//! stalls the render thread. Audio chunks arrive from `regia_audio`'s lock-free stereo final-mix
//! tap on a separate channel and are interleaved into 20 ms packets in presentation-timestamp order.
//!
//! Only royalty-free containers (`.mkv`, `.webm`) and codecs are accepted; patent-pooled codecs
//! (`h264`, `hevc`, `prores`, `aac`, `mp3`) and containers (`.mp4`, `.mov`, `.avi`) are refused
//! with `capture_codec_patented` / `capture_container_unsupported`.

use std::collections::VecDeque;
use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Instant;

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded};
use regia_render::{CapturePixelFormat, CapturedFrame, FrameBufferPool, RingStats};
use serde::{Deserialize, Serialize};

use crate::codec::{PCM_FLOAT, RAW_VIDEO};
use crate::container::TrackKind;
use crate::encode::{EncodeSettings, check_picture, replace_finished_part, rgba_to_i420};
use crate::mux::{LiveMkvFileWriter, MatroskaTrack, WebmColour};

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
use std::process::{Child, ChildStdin, Command, Stdio};

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
use crate::mux::LiveMkvWriter;

/// Minimum bounded video queue depth between the readback ring and the encoder thread.
pub const MIN_ENCODER_QUEUE_DEPTH: usize = 2;
/// Default bounded video queue depth (absorbs hardware encoder startup without stalling).
pub const DEFAULT_ENCODER_QUEUE_DEPTH: usize = 32;
/// Maximum bounded video queue depth.
pub const MAX_ENCODER_QUEUE_DEPTH: usize = 180;
/// Maximum drop events kept in [`DropFailureReport::events`].
pub const MAX_DROP_EVENTS: usize = 64;
/// Bounded audio chunk channel capacity (~8.5 s at 60 fps).
const AUDIO_QUEUE_CAPACITY: usize = 512;
/// Video track number in live-captured containers.
const VIDEO_TRACK: u64 = 1;
/// Audio track number in live-captured containers.
const AUDIO_TRACK: u64 = 2;
/// MuxingApp / WritingApp string written into Matroska headers.
const LIVE_WRITING_APP: &str = "Regia Engine live_capture";
/// Maximum stderr bytes captured from an external encoder subprocess.
#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
const MAX_SUBPROCESS_STDERR: usize = 64 * 1024;
/// Maximum pending video frames held waiting for audio timestamps to catch up before flushing.
const MAX_PENDING_VIDEO_SYNC: usize = 3;

/// Typed error from live-capture validation or startup.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct LiveCaptureError {
    /// Stable lowercase ASCII/underscore protocol error code.
    pub code: &'static str,
    /// Actionable message.
    pub message: String,
}

impl LiveCaptureError {
    /// Creates a typed error with `code`.
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Royalty-free intermediate codec choices for live capture (Spec 50 § 1, ADR-1593, ADR-15934).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveCaptureCodec {
    /// Picks the fastest available lossless or visually lossless royalty-free encoder for the host
    /// and resolution (`av1_nvenc` -> `ffv1` at <= 1440p -> `raw_mkv`).
    #[default]
    Auto,
    /// Pure-Rust in-process lossless Matroska (`V_UNCOMPRESSED` I420 + `A_PCM/FLOAT/IEEE`).
    /// Works on every platform with zero external tools.
    RawMkv,
    /// Lossless FFV1 v3 (`V_FFV1`, slices + slice CRC-32) + lossless `pcm_s16le` in `.mkv` via a
    /// streaming Matroska pipe to `ffmpeg` (ADR-267 non-copyleft boundary).
    Ffv1,
    /// Visually lossless VP9 (`V_VP9`, realtime row-mt, CRF 18) + `libopus` (256 kbps) in `.webm`.
    Vp9,
    /// Visually lossless hardware AV1 (`V_AV1`, `av1_nvenc` constqp 16) + `libopus` (256 kbps) in
    /// `.webm`.
    Av1Nvenc,
    /// In-process pure-Rust AV1 (`rav1e`) + `unsafe-libopus` in `.webm` (`media-encode` feature).
    Av1Sw,
}

impl LiveCaptureCodec {
    /// Parses a wire codec name, refusing patent-pooled codecs with `capture_codec_patented`.
    ///
    /// # Errors
    /// `capture_codec_patented` for H.264/HEVC/ProRes/DNxHR/AAC/MP3, or `capture_codec_unknown`.
    pub fn parse(name: &str) -> Result<Self, LiveCaptureError> {
        match name.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "raw_mkv" | "raw" | "mkv_raw" => Ok(Self::RawMkv),
            "ffv1" => Ok(Self::Ffv1),
            "vp9" => Ok(Self::Vp9),
            "av1_nvenc" | "nvenc_av1" => Ok(Self::Av1Nvenc),
            "av1_sw" | "av1" | "webm" => Ok(Self::Av1Sw),
            "h264" | "avc" | "x264" | "libx264" | "h264_nvenc" | "hevc" | "h265" | "x265" | "libx265"
            | "hevc_nvenc" | "prores" | "prores4444" | "dnxhr" | "dnxhd" | "aac" | "mp3" | "mpeg4" => {
                Err(LiveCaptureError::new(
                    "capture_codec_patented",
                    format!(
                        "codec `{name}` is patent-pooled or proprietary; live capture allows only royalty-free \
                     codecs (auto, raw_mkv, ffv1, vp9, av1_nvenc, av1_sw)"
                    ),
                ))
            }
            _ => Err(LiveCaptureError::new(
                "capture_codec_unknown",
                format!(
                    "unknown live capture codec `{name}` (supported: auto, raw_mkv, ffv1, vp9, av1_nvenc, av1_sw)"
                ),
            )),
        }
    }

    /// Stable wire name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::RawMkv => "raw_mkv",
            Self::Ffv1 => "ffv1",
            Self::Vp9 => "vp9",
            Self::Av1Nvenc => "av1_nvenc",
            Self::Av1Sw => "av1_sw",
        }
    }

    /// Container extension for a resolved (non-`Auto`) codec.
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Auto | Self::RawMkv | Self::Ffv1 => "mkv",
            Self::Vp9 | Self::Av1Nvenc | Self::Av1Sw => "webm",
        }
    }

    /// Container format name.
    #[must_use]
    pub const fn container(self) -> &'static str {
        match self {
            Self::Auto | Self::RawMkv | Self::Ffv1 => "matroska",
            Self::Vp9 | Self::Av1Nvenc | Self::Av1Sw => "webm",
        }
    }

    /// Audio codec name written when audio capture is enabled.
    #[must_use]
    pub const fn audio_codec_name(self) -> &'static str {
        match self {
            Self::Auto | Self::RawMkv => "pcm_f32le",
            Self::Ffv1 => "pcm_s16le",
            Self::Vp9 | Self::Av1Nvenc | Self::Av1Sw => "opus",
        }
    }

    /// Encoder backend label reported in status/reports.
    #[must_use]
    pub const fn backend_name(self) -> &'static str {
        match self {
            Self::Auto | Self::RawMkv => "in_process_mkv_raw",
            Self::Ffv1 => "ffmpeg_pipe_ffv1",
            Self::Vp9 => "ffmpeg_pipe_vp9",
            Self::Av1Nvenc => "ffmpeg_pipe_av1_nvenc",
            Self::Av1Sw => "in_process_rav1e",
        }
    }
}

/// Validates a user-supplied output path extension against Spec 50's royalty-free container rule
/// and resolves the final path for `codec`.
///
/// # Errors
/// `capture_container_unsupported` for patented/unsupported container extensions (`.mp4`, `.mov`,
/// `.avi`, `.ts`, etc.) or an extension that contradicts the resolved codec's container.
pub fn resolve_output_path(path: &Path, codec: LiveCaptureCodec) -> Result<PathBuf, LiveCaptureError> {
    let expected = codec.extension();
    match path.extension().and_then(|e| e.to_str()) {
        None => {
            let mut with_ext = path.as_os_str().to_owned();
            with_ext.push(".");
            with_ext.push(expected);
            Ok(PathBuf::from(with_ext))
        }
        Some(ext) => {
            let lower = ext.to_ascii_lowercase();
            match lower.as_str() {
                "mp4" | "m4v" | "mov" | "avi" | "ts" | "m2ts" | "wmv" | "flv" => Err(LiveCaptureError::new(
                    "capture_container_unsupported",
                    format!(
                        "container `.{ext}` is not allowed (Spec 50 permits only royalty-free .mkv and .webm)"
                    ),
                )),
                "mkv" if expected == "mkv" => Ok(path.to_path_buf()),
                "webm" if expected == "webm" => Ok(path.to_path_buf()),
                "mkv" if expected == "webm" => Ok(path.to_path_buf()),
                "webm" if expected == "mkv" => Err(LiveCaptureError::new(
                    "capture_container_unsupported",
                    format!(
                        "codec `{}` writes Matroska (.mkv), not .webm; use .mkv or choose av1_nvenc, vp9, or av1_sw",
                        codec.name()
                    ),
                )),
                _ => Err(LiveCaptureError::new(
                    "capture_container_unsupported",
                    format!(
                        "unsupported output extension `.{ext}` (use .{expected} for codec `{}`)",
                        codec.name()
                    ),
                )),
            }
        }
    }
}

/// Frame timestamping and pacing policy for a live capture session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LiveCapturePacing {
    /// Monotonic real-time wall-clock timestamps anchored at capture start; intervals exceeding
    /// `1.5 * nominal_frame_period` count missed frame intervals in [`DropCounts::pacing`].
    #[default]
    Realtime,
    /// Deterministic rational timestamps `frame_index * fps_den / fps_num` per captured frame
    /// (for fixed-step tests and deterministic harnesses; pipeline drops still fail hard).
    Fixed,
}

impl LiveCapturePacing {
    /// Parses `"realtime"` or `"fixed"`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "realtime" => Some(Self::Realtime),
            "fixed" => Some(Self::Fixed),
            _ => None,
        }
    }

    /// Stable wire name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Realtime => "realtime",
            Self::Fixed => "fixed",
        }
    }
}

/// Cause of a dropped frame or audio drop during live capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropCause {
    /// All GPU readback ring slots were occupied; frame dropped without stalling.
    ReadbackRing,
    /// Encoder thread's bounded frame queue was full; frame dropped without stalling.
    EncoderQueue,
    /// GPU readback mapping or render error prevented frame delivery.
    ReadbackError,
    /// Wall-clock gap between consecutive frames exceeded 1.5x the target frame period.
    PacingGap,
    /// Audio mix tap ring or audio channel overflowed.
    AudioRing,
}

/// One recorded drop event inside [`DropFailureReport`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DropEvent {
    /// Capture frame index where the drop was observed.
    pub frame_index: u64,
    /// Capture timestamp in milliseconds.
    pub pts_ms: f64,
    /// Cause category.
    pub cause: DropCause,
    /// Human-readable diagnostic.
    pub detail: String,
}

/// Per-cause drop counts accumulated across a live capture session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DropCounts {
    /// Video frames dropped because the GPU readback ring was full.
    pub readback_ring: u64,
    /// Video frames dropped because the encoder queue was full.
    pub encoder_queue: u64,
    /// Video frames dropped due to GPU readback/render errors.
    pub readback_error: u64,
    /// Missed frame slots detected by real-time pacing gap analysis.
    pub pacing: u64,
    /// Stereo audio frames dropped from the audio tap or channel.
    pub audio_samples: u64,
}

impl DropCounts {
    /// Total dropped video frames across all causes.
    #[must_use]
    pub const fn total_video_drops(self) -> u64 {
        self.readback_ring
            .saturating_add(self.encoder_queue)
            .saturating_add(self.readback_error)
            .saturating_add(self.pacing)
    }

    /// True if any video frame or audio sample was dropped.
    #[must_use]
    pub const fn any_drops(self) -> bool {
        self.total_video_drops() > 0 || self.audio_samples > 0
    }
}

/// Structured hard failure report produced whenever frames or audio are dropped or encoding fails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DropFailureReport {
    /// Protocol failure code (`capture_frames_dropped` or `capture_encode_failed`).
    pub code: String,
    /// One-line summary of what failed and why.
    pub summary: String,
    /// Total dropped video frames.
    pub dropped_frames: u64,
    /// Total dropped stereo audio frames.
    pub dropped_audio_samples: u64,
    /// Per-cause drop counts.
    pub drops: DropCounts,
    /// First [`MAX_DROP_EVENTS`] drop events in chronological order.
    pub events: Vec<DropEvent>,
    /// True if more drop events occurred than `events` holds.
    pub events_truncated: bool,
    /// Actionable remediation hint.
    pub hint: String,
}

/// Configuration for starting a [`LiveCaptureSession`].
#[derive(Debug, Clone)]
pub struct LiveCaptureConfig {
    /// Output file path (extension resolved if omitted).
    pub output_path: PathBuf,
    /// Frame width in pixels (even, `16..=8192`).
    pub width: u32,
    /// Frame height in pixels (even, `16..=8192`).
    pub height: u32,
    /// Target frame rate numerator (e.g., `60`).
    pub fps_num: u32,
    /// Target frame rate denominator (e.g., `1`).
    pub fps_den: u32,
    /// Requested royalty-free codec (`Auto` resolves on start).
    pub codec: LiveCaptureCodec,
    /// Capture stereo game audio mix in sync.
    pub audio: bool,
    /// Audio mix sample rate in Hz (e.g., `48_000`).
    pub audio_sample_rate: u32,
    /// Bounded encoder frame queue depth (`MIN_ENCODER_QUEUE_DEPTH..=MAX_ENCODER_QUEUE_DEPTH`).
    pub queue_depth: usize,
    /// Timestamping/pacing mode.
    pub pacing: LiveCapturePacing,
    /// Mark the final report as a hard failure when any frame or audio sample is dropped.
    pub fail_on_drop: bool,
    /// Optional software AV1 settings used only by [`LiveCaptureCodec::Av1Sw`].
    pub encode_settings: EncodeSettings,
}

impl LiveCaptureConfig {
    /// Validates dimensions, frame rate, audio rate, and queue bounds.
    ///
    /// # Errors
    /// Returns [`LiveCaptureError`] with a protocol code on invalid settings.
    pub fn validate(&self) -> Result<(), LiveCaptureError> {
        check_picture(self.width, self.height, self.fps_num, self.fps_den).map_err(|e| {
            let code = match e.code {
                "encode_bad_size" => "capture_bad_size",
                "encode_bad_fps" => "capture_bad_fps",
                _ => "capture_bad_params",
            };
            LiveCaptureError::new(code, e.message)
        })?;
        if self.audio && !(8_000..=192_000).contains(&self.audio_sample_rate) {
            return Err(LiveCaptureError::new(
                "capture_bad_audio_rate",
                format!(
                    "audio_sample_rate {} Hz is outside 8000..=192000",
                    self.audio_sample_rate
                ),
            ));
        }
        if !(MIN_ENCODER_QUEUE_DEPTH..=MAX_ENCODER_QUEUE_DEPTH).contains(&self.queue_depth) {
            return Err(LiveCaptureError::new(
                "capture_bad_queue_depth",
                format!(
                    "queue_depth {} is outside {MIN_ENCODER_QUEUE_DEPTH}..={MAX_ENCODER_QUEUE_DEPTH}",
                    self.queue_depth
                ),
            ));
        }
        if self.codec == LiveCaptureCodec::Av1Sw {
            self.encode_settings
                .check()
                .map_err(|e| LiveCaptureError::new("capture_bad_params", e.message))?;
        }
        Ok(())
    }
}

/// Snapshot of live capture progress returned by [`LiveCaptureSession::status`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveCaptureSnapshot {
    /// Output file path.
    pub path: String,
    /// Resolved codec name.
    pub codec: String,
    /// Container format (`matroska` or `webm`).
    pub container: String,
    /// Encoder backend label.
    pub backend: String,
    /// Audio codec name (`none` when audio is disabled).
    pub audio_codec: String,
    /// Picture width.
    pub width: u32,
    /// Picture height.
    pub height: u32,
    /// Target frame rate numerator.
    pub fps_num: u32,
    /// Target frame rate denominator.
    pub fps_den: u32,
    /// Pacing mode name.
    pub pacing: String,
    /// Frames enqueued from the render path.
    pub frames_captured: u64,
    /// Frames written by the encoder thread so far.
    pub frames_encoded: u64,
    /// Total dropped video frames.
    pub dropped_frames: u64,
    /// Per-cause drop counts.
    pub drops: DropCounts,
    /// Current encoder queue occupancy.
    pub encoder_queue_depth: usize,
    /// Peak encoder queue occupancy.
    pub encoder_queue_peak: usize,
    /// Configured encoder queue capacity.
    pub encoder_queue_capacity: usize,
    /// Stereo audio frames captured so far.
    pub audio_samples_captured: u64,
    /// Audio sample rate in Hz (0 when audio disabled).
    pub audio_sample_rate: u32,
    /// Last measured A/V sync offset (ms).
    pub av_sync_offset_ms: f64,
    /// Maximum observed A/V sync offset (ms).
    pub max_av_sync_offset_ms: f64,
    /// Mean encoder-thread per-frame processing time (ms).
    pub encode_ms_avg: f64,
    /// Maximum encoder-thread per-frame processing time (ms).
    pub encode_ms_max: f64,
    /// Bytes written to disk so far (or final file size on stop).
    pub bytes_written: u64,
    /// Captured media duration in milliseconds.
    pub duration_ms: f64,
    /// Active encoder thread error, if any.
    pub encoder_error: Option<String>,
}

/// Final report returned by [`LiveCaptureSession::stop`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveCaptureReport {
    /// `true` iff zero drops occurred (or `fail_on_drop` is false) and encoding succeeded.
    pub ok: bool,
    /// `"ok"` or `"failed"`.
    pub status: String,
    /// Protocol error code when `ok` is `false`.
    pub error_code: Option<String>,
    /// Final capture statistics.
    pub stats: LiveCaptureSnapshot,
    /// GPU readback ring counters (when driven by [`regia_render::AsyncReadbackRing`]).
    pub ring_depth: usize,
    /// Peak GPU readback ring occupancy.
    pub ring_peak: usize,
    /// Mean render-thread CPU capture overhead per frame (ms).
    pub capture_cpu_ms_avg: f64,
    /// Max render-thread CPU capture overhead per frame (ms).
    pub capture_cpu_ms_max: f64,
    /// Hard failure report when frames/audio dropped or encoding failed.
    pub failure_report: Option<DropFailureReport>,
}

/// Shared progress + drop ledger updated by both the render thread and encoder thread.
#[derive(Debug, Default)]
struct SharedState {
    frames_captured: u64,
    frames_encoded: u64,
    drops: DropCounts,
    drop_events: Vec<DropEvent>,
    events_truncated: bool,
    encoder_queue_peak: usize,
    audio_samples_captured: u64,
    av_sync_offset_ms: f64,
    max_av_sync_offset_ms: f64,
    encode_ms_total: f64,
    encode_ms_max: f64,
    bytes_written: u64,
    last_video_pts_ns: i64,
    last_audio_pts_ns: i64,
    encoder_error: Option<String>,
}

impl SharedState {
    fn record_drop(&mut self, cause: DropCause, frame_index: u64, pts_ns: i64, detail: String) {
        match cause {
            DropCause::ReadbackRing => self.drops.readback_ring += 1,
            DropCause::EncoderQueue => self.drops.encoder_queue += 1,
            DropCause::ReadbackError => self.drops.readback_error += 1,
            DropCause::PacingGap => self.drops.pacing += 1,
            DropCause::AudioRing => self.drops.audio_samples += 1,
        }
        if self.drop_events.len() < MAX_DROP_EVENTS {
            self.drop_events.push(DropEvent {
                frame_index,
                pts_ms: pts_ns as f64 / 1_000_000.0,
                cause,
                detail,
            });
        } else {
            self.events_truncated = true;
        }
    }

    fn record_audio_drop(&mut self, dropped_frames: u64, frame_index: u64, pts_ns: i64, detail: String) {
        if dropped_frames == 0 {
            return;
        }
        self.drops.audio_samples = self.drops.audio_samples.saturating_add(dropped_frames);
        if self.drop_events.len() < MAX_DROP_EVENTS {
            self.drop_events.push(DropEvent {
                frame_index,
                pts_ms: pts_ns as f64 / 1_000_000.0,
                cause: DropCause::AudioRing,
                detail,
            });
        } else {
            self.events_truncated = true;
        }
    }

    fn record_pacing_drops(&mut self, missed: u64, frame_index: u64, pts_ns: i64, detail: String) {
        if missed == 0 {
            return;
        }
        self.drops.pacing = self.drops.pacing.saturating_add(missed);
        if self.drop_events.len() < MAX_DROP_EVENTS {
            self.drop_events.push(DropEvent {
                frame_index,
                pts_ms: pts_ns as f64 / 1_000_000.0,
                cause: DropCause::PacingGap,
                detail,
            });
        } else {
            self.events_truncated = true;
        }
    }
}

struct VideoWork {
    frame: CapturedFrame,
    pool: Option<Arc<FrameBufferPool>>,
}

struct AudioWork {
    sample_rate: u32,
    samples: Vec<f32>,
}

/// Result of [`LiveCaptureSession::try_push_video`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushVideoResult {
    /// Queued to the encoder thread without blocking.
    Queued,
    /// Dropped because the bounded encoder queue was full (pixel buffer recycled immediately).
    DroppedQueueFull,
    /// The encoder thread already exited due to an error.
    EncoderFailed,
}

/// Lightweight producer handle cloned out of [`LiveCaptureSession::producer`] for the render
/// thread's [`regia_render::LiveFrameSink`]. Must be dropped before calling
/// [`LiveCaptureSession::stop`] so the video channel closes cleanly.
#[derive(Clone)]
pub struct LiveCaptureProducer {
    video_tx: Sender<VideoWork>,
    shared: Arc<Mutex<SharedState>>,
    queue_depth: usize,
}

impl LiveCaptureProducer {
    /// Records that a frame was submitted to the capture pipeline.
    pub fn note_frame_captured(&self) {
        let mut s = lock_state(&self.shared);
        s.frames_captured += 1;
    }

    /// Records a drop observed before the encoder queue.
    pub fn record_drop(&self, cause: DropCause, frame_index: u64, pts_ns: i64, detail: String) {
        let mut s = lock_state(&self.shared);
        s.record_drop(cause, frame_index, pts_ns, detail);
    }

    /// Records missed frame slots detected by real-time pacing gap analysis.
    pub fn record_pacing_drops(&self, missed: u64, frame_index: u64, pts_ns: i64, detail: String) {
        let mut s = lock_state(&self.shared);
        s.record_pacing_drops(missed, frame_index, pts_ns, detail);
    }

    /// Enqueues a read-back video frame to the encoder thread without blocking.
    pub fn try_push_video(
        &self,
        frame: CapturedFrame,
        pool: Option<Arc<FrameBufferPool>>,
    ) -> PushVideoResult {
        let frame_index = frame.meta.frame_index;
        let pts_ns = frame.meta.pts_ns;
        match self.video_tx.try_send(VideoWork { frame, pool }) {
            Ok(()) => {
                let depth = self.video_tx.len();
                let mut s = lock_state(&self.shared);
                if depth > s.encoder_queue_peak {
                    s.encoder_queue_peak = depth;
                }
                PushVideoResult::Queued
            }
            Err(TrySendError::Full(work)) => {
                if let Some(pool) = work.pool {
                    pool.give(work.frame.pixels);
                }
                let mut s = lock_state(&self.shared);
                s.record_drop(
                    DropCause::EncoderQueue,
                    frame_index,
                    pts_ns,
                    format!(
                        "encoder queue full ({} frames queued); encoder could not keep up",
                        self.queue_depth
                    ),
                );
                PushVideoResult::DroppedQueueFull
            }
            Err(TrySendError::Disconnected(work)) => {
                if let Some(pool) = work.pool {
                    pool.give(work.frame.pixels);
                }
                PushVideoResult::EncoderFailed
            }
        }
    }
}

/// Active live capture encoder session owning the dedicated encoder thread (ADR-15934).
pub struct LiveCaptureSession {
    resolved_codec: LiveCaptureCodec,
    output_path: PathBuf,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    audio: bool,
    audio_sample_rate: u32,
    queue_depth: usize,
    pacing: LiveCapturePacing,
    fail_on_drop: bool,
    video_tx: Option<Sender<VideoWork>>,
    audio_tx: Option<Sender<AudioWork>>,
    shared: Arc<Mutex<SharedState>>,
    worker: Option<JoinHandle<Result<u64, String>>>,
}

impl LiveCaptureSession {
    /// Resolves `config.codec` (`Auto` probes host encoders), validates output container/codec
    /// rules, creates the output directory, and spawns the dedicated encoder thread.
    ///
    /// # Errors
    /// Returns [`LiveCaptureError`] if settings, codec, container, or encoder startup fail.
    pub fn start(config: LiveCaptureConfig) -> Result<Self, LiveCaptureError> {
        config.validate()?;
        let resolved_codec = resolve_codec(config.codec, config.width, config.height)?;
        let output_path = resolve_output_path(&config.output_path, resolved_codec)?;
        if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| LiveCaptureError::new("capture_io", format!("{}: {e}", parent.display())))?;
        }

        let backend = open_backend(&BackendOpenParams {
            codec: resolved_codec,
            output_path: &output_path,
            width: config.width,
            height: config.height,
            fps_num: config.fps_num,
            fps_den: config.fps_den,
            audio: config.audio,
            audio_rate: config.audio_sample_rate,
            encode_settings: &config.encode_settings,
        })?;

        let (video_tx, video_rx) = bounded::<VideoWork>(config.queue_depth);
        let (audio_tx, audio_rx) = bounded::<AudioWork>(AUDIO_QUEUE_CAPACITY);
        let shared = Arc::new(Mutex::new(SharedState::default()));
        let thread_params = EncoderThreadParams {
            backend,
            video_rx,
            audio_rx,
            shared: Arc::clone(&shared),
            width: config.width,
            height: config.height,
            fps_num: config.fps_num,
            fps_den: config.fps_den,
            audio_enabled: config.audio,
            initial_audio_rate: config.audio_sample_rate,
        };

        let worker = std::thread::Builder::new()
            .name("regia-live-capture-encode".into())
            .spawn(move || run_encoder_thread(thread_params))
            .map_err(|e| {
                LiveCaptureError::new(
                    "capture_encoder_start",
                    format!("cannot spawn encoder thread: {e}"),
                )
            })?;

        Ok(Self {
            resolved_codec,
            output_path,
            width: config.width,
            height: config.height,
            fps_num: config.fps_num,
            fps_den: config.fps_den,
            audio: config.audio,
            audio_sample_rate: config.audio_sample_rate,
            queue_depth: config.queue_depth,
            pacing: config.pacing,
            fail_on_drop: config.fail_on_drop,
            video_tx: Some(video_tx),
            audio_tx: Some(audio_tx),
            shared,
            worker: Some(worker),
        })
    }

    /// Resolved codec used by this session.
    #[must_use]
    pub fn codec(&self) -> LiveCaptureCodec {
        self.resolved_codec
    }

    /// Final output file path.
    #[must_use]
    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    /// Creates a producer handle for pushing video frames from a render-thread sink.
    /// Drop every handle before calling [`Self::stop`] so the encoder thread drains and exits.
    #[must_use]
    pub fn producer(&self) -> Option<LiveCaptureProducer> {
        self.video_tx.as_ref().map(|tx| LiveCaptureProducer {
            video_tx: tx.clone(),
            shared: Arc::clone(&self.shared),
            queue_depth: self.queue_depth,
        })
    }

    /// Records that a frame was submitted to the capture pipeline.
    pub fn note_frame_captured(&self) {
        let mut s = lock_state(&self.shared);
        s.frames_captured += 1;
    }

    /// Records a drop observed before the encoder queue (GPU readback ring full, map error, etc.).
    pub fn record_drop(&self, cause: DropCause, frame_index: u64, pts_ns: i64, detail: String) {
        let mut s = lock_state(&self.shared);
        s.record_drop(cause, frame_index, pts_ns, detail);
    }

    /// Records missed frame slots detected by real-time pacing gap analysis.
    pub fn record_pacing_drops(&self, missed: u64, frame_index: u64, pts_ns: i64, detail: String) {
        let mut s = lock_state(&self.shared);
        s.record_pacing_drops(missed, frame_index, pts_ns, detail);
    }

    /// Enqueues a read-back video frame to the encoder thread without blocking.
    pub fn try_push_video(
        &self,
        frame: CapturedFrame,
        pool: Option<Arc<FrameBufferPool>>,
    ) -> PushVideoResult {
        let Some(tx) = self.video_tx.as_ref() else {
            if let Some(pool) = pool {
                pool.give(frame.pixels);
            }
            return PushVideoResult::EncoderFailed;
        };
        let frame_index = frame.meta.frame_index;
        let pts_ns = frame.meta.pts_ns;
        match tx.try_send(VideoWork { frame, pool }) {
            Ok(()) => {
                let depth = tx.len();
                let mut s = lock_state(&self.shared);
                if depth > s.encoder_queue_peak {
                    s.encoder_queue_peak = depth;
                }
                PushVideoResult::Queued
            }
            Err(TrySendError::Full(work)) => {
                if let Some(pool) = work.pool {
                    pool.give(work.frame.pixels);
                }
                let mut s = lock_state(&self.shared);
                s.record_drop(
                    DropCause::EncoderQueue,
                    frame_index,
                    pts_ns,
                    format!(
                        "encoder queue full ({} frames queued); encoder could not keep up",
                        self.queue_depth
                    ),
                );
                PushVideoResult::DroppedQueueFull
            }
            Err(TrySendError::Disconnected(work)) => {
                if let Some(pool) = work.pool {
                    pool.give(work.frame.pixels);
                }
                PushVideoResult::EncoderFailed
            }
        }
    }

    /// Enqueues interleaved stereo `f32` audio samples (`L, R, ...`) without blocking.
    pub fn push_audio(
        &self,
        sample_rate: u32,
        samples: Vec<f32>,
        dropped_tap_frames: u64,
        frame_index: u64,
        pts_ns: i64,
    ) {
        if !self.audio {
            return;
        }
        if dropped_tap_frames > 0 {
            let mut s = lock_state(&self.shared);
            s.record_audio_drop(
                dropped_tap_frames,
                frame_index,
                pts_ns,
                format!("audio capture tap ring overflowed by {dropped_tap_frames} stereo frame(s)"),
            );
        }
        if samples.is_empty() {
            return;
        }
        let stereo_frames = (samples.len() / 2) as u64;
        let Some(tx) = self.audio_tx.as_ref() else {
            return;
        };
        match tx.try_send(AudioWork { sample_rate, samples }) {
            Ok(()) => {
                let mut s = lock_state(&self.shared);
                s.audio_samples_captured = s.audio_samples_captured.saturating_add(stereo_frames);
            }
            Err(TrySendError::Full(_)) => {
                let mut s = lock_state(&self.shared);
                s.record_audio_drop(
                    stereo_frames,
                    frame_index,
                    pts_ns,
                    format!("audio encoder channel full; dropped {stereo_frames} stereo frame(s)"),
                );
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Snapshot of current capture statistics (lock-brief, non-blocking).
    #[must_use]
    pub fn status(&self) -> LiveCaptureSnapshot {
        let queue_now = self.video_tx.as_ref().map_or(0, Sender::len);
        let s = lock_state(&self.shared);
        self.build_snapshot(&s, queue_now)
    }

    /// Closes the frame and audio queues, joins the encoder thread, finalizes the output file, and
    /// produces the final [`LiveCaptureReport`] (including a hard failure report if any frames or
    /// audio samples were dropped or encoding failed).
    pub fn stop(mut self, ring_stats: Option<RingStats>) -> LiveCaptureReport {
        self.video_tx = None;
        self.audio_tx = None;
        let worker_result = match self.worker.take().map(JoinHandle::join) {
            Some(Ok(res)) => res,
            Some(Err(_)) => Err("live capture encoder thread panicked".to_string()),
            None => Err("live capture encoder thread missing".to_string()),
        };

        let mut s = lock_state(&self.shared);
        match worker_result {
            Ok(bytes) => {
                s.bytes_written = bytes;
            }
            Err(err) => {
                s.encoder_error.get_or_insert(err);
            }
        }
        let snapshot = self.build_snapshot(&s, 0);
        let failure_report = build_failure_report(&s, self.fail_on_drop);
        let ok = failure_report.is_none();
        let error_code = failure_report.as_ref().map(|r| r.code.clone());
        let status = if ok { "ok" } else { "failed" }.to_string();

        let (ring_depth, ring_peak, capture_cpu_ms_avg, capture_cpu_ms_max) = match ring_stats {
            Some(r) => {
                let denom = r.enqueued.max(1) as f64;
                (
                    r.ring_depth,
                    r.in_flight_peak,
                    (r.cpu_drain_ms_total + r.cpu_enqueue_ms_total) / denom,
                    r.cpu_overhead_ms_max,
                )
            }
            None => (0, 0, 0.0, 0.0),
        };

        if let Some(report) = &failure_report {
            tracing::error!(
                target: "regia_media",
                code = report.code.as_str(),
                dropped_frames = report.dropped_frames,
                dropped_audio_samples = report.dropped_audio_samples,
                "{}",
                report.summary
            );
        }

        LiveCaptureReport {
            ok,
            status,
            error_code,
            stats: snapshot,
            ring_depth,
            ring_peak,
            capture_cpu_ms_avg,
            capture_cpu_ms_max,
            failure_report,
        }
    }

    fn build_snapshot(&self, s: &SharedState, queue_now: usize) -> LiveCaptureSnapshot {
        let frame_ns = (u64::from(self.fps_den) * 1_000_000_000) / u64::from(self.fps_num.max(1));
        let video_dur_ns = if s.frames_encoded > 0 {
            (s.last_video_pts_ns.max(0) as u64).saturating_add(frame_ns)
        } else {
            0
        };
        let audio_dur_ns = if self.audio && self.audio_sample_rate > 0 {
            s.audio_samples_captured.saturating_mul(1_000_000_000) / u64::from(self.audio_sample_rate)
        } else {
            0
        };
        let duration_ms = video_dur_ns.max(audio_dur_ns) as f64 / 1_000_000.0;
        let encode_ms_avg = if s.frames_encoded > 0 {
            s.encode_ms_total / s.frames_encoded as f64
        } else {
            0.0
        };
        LiveCaptureSnapshot {
            path: self.output_path.display().to_string(),
            codec: self.resolved_codec.name().to_string(),
            container: self.resolved_codec.container().to_string(),
            backend: self.resolved_codec.backend_name().to_string(),
            audio_codec: if self.audio {
                self.resolved_codec.audio_codec_name().to_string()
            } else {
                "none".to_string()
            },
            width: self.width,
            height: self.height,
            fps_num: self.fps_num,
            fps_den: self.fps_den,
            pacing: self.pacing.name().to_string(),
            frames_captured: s.frames_captured,
            frames_encoded: s.frames_encoded,
            dropped_frames: s.drops.total_video_drops(),
            drops: s.drops,
            encoder_queue_depth: queue_now,
            encoder_queue_peak: s.encoder_queue_peak,
            encoder_queue_capacity: self.queue_depth,
            audio_samples_captured: s.audio_samples_captured,
            audio_sample_rate: if self.audio { self.audio_sample_rate } else { 0 },
            av_sync_offset_ms: s.av_sync_offset_ms,
            max_av_sync_offset_ms: s.max_av_sync_offset_ms,
            encode_ms_avg,
            encode_ms_max: s.encode_ms_max,
            bytes_written: s.bytes_written,
            duration_ms,
            encoder_error: s.encoder_error.clone(),
        }
    }
}

fn lock_state(mutex: &Mutex<SharedState>) -> std::sync::MutexGuard<'_, SharedState> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn build_failure_report(s: &SharedState, fail_on_drop: bool) -> Option<DropFailureReport> {
    if let Some(err) = &s.encoder_error {
        return Some(DropFailureReport {
            code: "capture_encode_failed".to_string(),
            summary: format!("live capture failed in encoder: {err}"),
            dropped_frames: s.drops.total_video_drops(),
            dropped_audio_samples: s.drops.audio_samples,
            drops: s.drops,
            events: s.drop_events.clone(),
            events_truncated: s.events_truncated,
            hint: "check disk space, permissions, and encoder availability".to_string(),
        });
    }
    if fail_on_drop && s.drops.any_drops() {
        let dropped_frames = s.drops.total_video_drops();
        let dropped_audio = s.drops.audio_samples;
        return Some(DropFailureReport {
            code: "capture_frames_dropped".to_string(),
            summary: format!(
                "live capture HARD FAILURE: dropped {dropped_frames} video frame(s) \
                 (readback_ring={}, encoder_queue={}, readback_error={}, pacing={}) and \
                 {dropped_audio} stereo audio frame(s)",
                s.drops.readback_ring, s.drops.encoder_queue, s.drops.readback_error, s.drops.pacing
            ),
            dropped_frames,
            dropped_audio_samples: dropped_audio,
            drops: s.drops,
            events: s.drop_events.clone(),
            events_truncated: s.events_truncated,
            hint: "use a faster codec (av1_nvenc or raw_mkv on NVMe), raise ring_depth/queue_depth, \
                   or record_inputs and re-render offline via render.out_start"
                .to_string(),
        });
    }
    None
}

// ---------------------------------------------------------------------------------------------------
// Codec resolution and backend construction
// ---------------------------------------------------------------------------------------------------

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
fn find_ffmpeg() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let exe = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    std::env::split_paths(&path)
        .map(|d| d.join(exe))
        .find(|p| p.is_file())
}

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
fn probe_ffmpeg_av1_nvenc(ffmpeg: &Path) -> bool {
    // Quick 1-frame hardware probe at 256x256: exits 0 only when an NVIDIA GPU with AV1 NVENC
    // (Ada/Blackwell) and working driver is present.
    Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=black:s=256x256:r=30:d=0.05",
            "-frames:v",
            "1",
            "-c:v",
            "av1_nvenc",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn resolve_codec(
    requested: LiveCaptureCodec,
    width: u32,
    height: u32,
) -> Result<LiveCaptureCodec, LiveCaptureError> {
    match requested {
        LiveCaptureCodec::Auto => {
            #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
            {
                if let Some(ffmpeg) = find_ffmpeg() {
                    if probe_ffmpeg_av1_nvenc(&ffmpeg) {
                        return Ok(LiveCaptureCodec::Av1Nvenc);
                    }
                    if u64::from(width) * u64::from(height) <= 2560 * 1440 {
                        return Ok(LiveCaptureCodec::Ffv1);
                    }
                }
            }
            let _ = (width, height);
            Ok(LiveCaptureCodec::RawMkv)
        }
        LiveCaptureCodec::Av1Sw => {
            if !crate::encode::available() {
                return Err(LiveCaptureError::new(
                    "capture_encoder_unavailable",
                    "av1_sw requires building with the `media-encode` feature",
                ));
            }
            Ok(LiveCaptureCodec::Av1Sw)
        }
        other => Ok(other),
    }
}

fn build_raw_tracks(
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    audio: bool,
    audio_rate: u32,
) -> Vec<MatroskaTrack> {
    let frame_ns = (u64::from(fps_den) * 1_000_000_000).div_ceil(u64::from(fps_num.max(1)));
    let mut tracks = vec![MatroskaTrack {
        number: VIDEO_TRACK,
        kind: TrackKind::Video,
        codec_id: RAW_VIDEO.to_string(),
        codec_private: Vec::new(),
        codec_delay_ns: 0,
        seek_pre_roll_ns: 0,
        default_duration_ns: Some(frame_ns),
        language: "und".into(),
        video: Some((
            width,
            height,
            Some(*b"I420"),
            Some(WebmColour::SRGB_BT709_LIMITED),
        )),
        audio: None,
    }];
    if audio {
        tracks.push(MatroskaTrack {
            number: AUDIO_TRACK,
            kind: TrackKind::Audio,
            codec_id: PCM_FLOAT.to_string(),
            codec_private: Vec::new(),
            codec_delay_ns: 0,
            seek_pre_roll_ns: 0,
            default_duration_ns: Some(20_000_000),
            language: "und".into(),
            video: None,
            audio: Some((f64::from(audio_rate), 2, Some(32))),
        });
    }
    tracks
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

enum CaptureBackend {
    RawMkv {
        writer: LiveMkvFileWriter<BufWriter<File>>,
        part_path: PathBuf,
        final_path: PathBuf,
    },
    #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
    FfmpegPipe {
        child: Child,
        writer: Option<LiveMkvWriter<BufWriter<ChildStdin>>>,
        stderr_thread: Option<JoinHandle<Vec<u8>>>,
        part_path: PathBuf,
        final_path: PathBuf,
    },
    #[cfg(feature = "media-encode")]
    Av1Sw {
        encoder: Box<crate::encode::webm::WebmEncoder>,
        audio_samples: Vec<f32>,
        audio_rate: u32,
        audio_enabled: bool,
    },
}

impl CaptureBackend {
    fn write_video_i420(&mut self, pts_ns: i64, i420: &[u8]) -> Result<u64, String> {
        match self {
            Self::RawMkv { writer, .. } => {
                writer
                    .write_borrowed(VIDEO_TRACK, pts_ns, true, i420)
                    .map_err(|e| format!("mkv write failed: {e}"))?;
                Ok(writer.stats().bytes)
            }
            #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
            Self::FfmpegPipe { writer, .. } => {
                let w = writer
                    .as_mut()
                    .ok_or_else(|| "ffmpeg pipe already closed".to_string())?;
                w.write_borrowed(VIDEO_TRACK, pts_ns, true, i420)
                    .map_err(|e| format!("ffmpeg video pipe write failed: {e}"))?;
                Ok(w.stats().bytes)
            }
            #[cfg(feature = "media-encode")]
            Self::Av1Sw { encoder, .. } => {
                encoder.push_i420(i420).map_err(|e| e.to_string())?;
                Ok(0)
            }
        }
    }

    fn write_audio_pcm_f32(
        &mut self,
        pts_ns: i64,
        samples: &[f32],
        scratch: &mut Vec<u8>,
    ) -> Result<u64, String> {
        if samples.is_empty() {
            return Ok(0);
        }
        match self {
            Self::RawMkv { writer, .. } => {
                fill_f32_le_bytes(samples, scratch);
                writer
                    .write_borrowed(AUDIO_TRACK, pts_ns, true, scratch)
                    .map_err(|e| format!("mkv audio write failed: {e}"))?;
                Ok(writer.stats().bytes)
            }
            #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
            Self::FfmpegPipe { writer, .. } => {
                let w = writer
                    .as_mut()
                    .ok_or_else(|| "ffmpeg pipe already closed".to_string())?;
                fill_f32_le_bytes(samples, scratch);
                w.write_borrowed(AUDIO_TRACK, pts_ns, true, scratch)
                    .map_err(|e| format!("ffmpeg audio pipe write failed: {e}"))?;
                Ok(w.stats().bytes)
            }
            #[cfg(feature = "media-encode")]
            Self::Av1Sw {
                audio_samples,
                audio_enabled,
                ..
            } => {
                if *audio_enabled {
                    audio_samples.extend_from_slice(samples);
                }
                Ok(0)
            }
        }
    }

    fn finish(self, duration_ns: u64) -> Result<u64, String> {
        match self {
            Self::RawMkv {
                writer,
                part_path,
                final_path,
            } => {
                let (buf, stats) = writer
                    .finish(duration_ns)
                    .map_err(|e| format!("{}: {e}", part_path.display()))?;
                let file = buf
                    .into_inner()
                    .map_err(|e| format!("{}: {}", part_path.display(), e.error()))?;
                file.sync_all()
                    .map_err(|e| format!("{}: {e}", part_path.display()))?;
                replace_finished_part(&part_path, &final_path).map_err(|e| {
                    let _ = std::fs::remove_file(&part_path);
                    format!("{}: {e}", final_path.display())
                })?;
                Ok(stats.bytes)
            }
            #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
            Self::FfmpegPipe {
                mut child,
                mut writer,
                mut stderr_thread,
                part_path,
                final_path,
            } => {
                let write_res = if let Some(w) = writer.take() {
                    w.finish().map(|_| ()).map_err(|e| format!("pipe flush: {e}"))
                } else {
                    Ok(())
                };
                let status = child
                    .wait()
                    .map_err(|e| format!("waiting for ffmpeg failed: {e}"))?;
                let stderr_bytes = stderr_thread
                    .take()
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                let stderr_text = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
                if let Err(err) = write_res {
                    let _ = std::fs::remove_file(&part_path);
                    return Err(if stderr_text.is_empty() {
                        err
                    } else {
                        format!("{err} (ffmpeg: {stderr_text})")
                    });
                }
                if !status.success() {
                    let _ = std::fs::remove_file(&part_path);
                    return Err(format!(
                        "ffmpeg exited with {status}{}",
                        if stderr_text.is_empty() {
                            String::new()
                        } else {
                            format!(": {stderr_text}")
                        }
                    ));
                }
                replace_finished_part(&part_path, &final_path).map_err(|e| {
                    let _ = std::fs::remove_file(&part_path);
                    format!("{}: {e}", final_path.display())
                })?;
                let size = std::fs::metadata(&final_path).map_or(0, |m| m.len());
                Ok(size)
            }
            #[cfg(feature = "media-encode")]
            Self::Av1Sw {
                encoder,
                audio_samples,
                audio_rate,
                audio_enabled,
            } => {
                let pcm = (audio_enabled && !audio_samples.is_empty()).then_some(crate::encode::wav::Pcm {
                    rate: audio_rate,
                    channels: 2,
                    samples: audio_samples,
                });
                let report = encoder.finish(pcm.as_ref()).map_err(|e| e.to_string())?;
                Ok(report.bytes)
            }
        }
    }
}

fn fill_f32_le_bytes(samples: &[f32], out: &mut Vec<u8>) {
    out.clear();
    out.reserve(samples.len() * 4);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
}

struct BackendOpenParams<'a> {
    codec: LiveCaptureCodec,
    output_path: &'a Path,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    audio: bool,
    audio_rate: u32,
    encode_settings: &'a EncodeSettings,
}

fn open_backend(p: &BackendOpenParams<'_>) -> Result<CaptureBackend, LiveCaptureError> {
    let _ = p.encode_settings;
    match p.codec {
        LiveCaptureCodec::Auto | LiveCaptureCodec::RawMkv => {
            let part_path = with_suffix(p.output_path, ".part");
            let file = File::create(&part_path)
                .map_err(|e| LiveCaptureError::new("capture_io", format!("{}: {e}", part_path.display())))?;
            let tracks = build_raw_tracks(p.width, p.height, p.fps_num, p.fps_den, p.audio, p.audio_rate);
            let writer = LiveMkvFileWriter::new(
                BufWriter::with_capacity(4 << 20, file),
                "matroska",
                LIVE_WRITING_APP,
                &tracks,
            )
            .map_err(|e| LiveCaptureError::new("capture_io", format!("{}: {e}", part_path.display())))?;
            Ok(CaptureBackend::RawMkv {
                writer,
                part_path,
                final_path: p.output_path.to_path_buf(),
            })
        }
        LiveCaptureCodec::Av1Sw => {
            #[cfg(feature = "media-encode")]
            {
                let encoder = crate::encode::webm::WebmEncoder::create(
                    p.output_path,
                    p.width,
                    p.height,
                    p.fps_num,
                    p.fps_den,
                    p.encode_settings,
                )
                .map_err(|e| LiveCaptureError::new(e.code, e.message))?;
                Ok(CaptureBackend::Av1Sw {
                    encoder: Box::new(encoder),
                    audio_samples: Vec::new(),
                    audio_rate: p.audio_rate,
                    audio_enabled: p.audio,
                })
            }
            #[cfg(not(feature = "media-encode"))]
            {
                Err(LiveCaptureError::new(
                    "capture_encoder_unavailable",
                    "av1_sw requires building with the `media-encode` feature",
                ))
            }
        }
        LiveCaptureCodec::Ffv1 | LiveCaptureCodec::Vp9 | LiveCaptureCodec::Av1Nvenc => {
            #[cfg(any(target_os = "android", target_arch = "wasm32"))]
            {
                Err(LiveCaptureError::new(
                    "capture_encoder_unavailable",
                    format!(
                        "codec `{}` is unavailable on this platform; use `raw_mkv`",
                        p.codec.name()
                    ),
                ))
            }
            #[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
            {
                let ffmpeg = find_ffmpeg().ok_or_else(|| {
                    LiveCaptureError::new(
                        "capture_encoder_unavailable",
                        format!(
                            "no `ffmpeg` binary found on PATH for codec `{}`; install ffmpeg or use `raw_mkv`",
                            p.codec.name()
                        ),
                    )
                })?;
                let part_path = with_suffix(p.output_path, ".part");
                let args = build_ffmpeg_live_args(p.codec, p.audio, &part_path);
                let mut child = Command::new(&ffmpeg)
                    .args(&args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| {
                        LiveCaptureError::new("capture_encoder_start", format!("failed to start ffmpeg: {e}"))
                    })?;
                let stdin = child.stdin.take().ok_or_else(|| {
                    LiveCaptureError::new("capture_encoder_start", "ffmpeg child has no stdin")
                })?;
                let stderr = child.stderr.take().ok_or_else(|| {
                    LiveCaptureError::new("capture_encoder_start", "ffmpeg child has no stderr")
                })?;
                let stderr_thread = std::thread::Builder::new()
                    .name("regia-live-capture-stderr".into())
                    .spawn(move || drain_capped(stderr, MAX_SUBPROCESS_STDERR))
                    .map_err(|e| {
                        let _ = child.kill();
                        let _ = child.wait();
                        LiveCaptureError::new(
                            "capture_encoder_start",
                            format!("cannot spawn stderr drain thread: {e}"),
                        )
                    })?;
                let tracks = build_raw_tracks(p.width, p.height, p.fps_num, p.fps_den, p.audio, p.audio_rate);
                let writer = match LiveMkvWriter::new(
                    BufWriter::with_capacity(2 << 20, stdin),
                    LIVE_WRITING_APP,
                    &tracks,
                    true,
                ) {
                    Ok(writer) => writer,
                    Err(e) => {
                        let _ = child.kill();
                        let _ = child.wait();
                        let _ = stderr_thread.join();
                        let _ = std::fs::remove_file(&part_path);
                        return Err(LiveCaptureError::new(
                            "capture_encoder_start",
                            format!("failed to write Matroska header to ffmpeg: {e}"),
                        ));
                    }
                };
                Ok(CaptureBackend::FfmpegPipe {
                    child,
                    writer: Some(writer),
                    stderr_thread: Some(stderr_thread),
                    part_path,
                    final_path: p.output_path.to_path_buf(),
                })
            }
        }
    }
}

/// Builds the `ffmpeg` command arguments for a royalty-free live-capture codec fed by a live
/// Matroska stream on stdin. Pure, so unit tests verify every codec flag without running `ffmpeg`.
#[must_use]
pub fn build_ffmpeg_live_args(codec: LiveCaptureCodec, audio: bool, out_path: &Path) -> Vec<String> {
    let mut args: Vec<String> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-nostdin",
        "-y",
        "-probesize",
        "32768",
        "-analyzeduration",
        "0",
        "-fflags",
        "nobuffer",
        "-f",
        "matroska",
        "-i",
        "-",
        "-map",
        "0:v:0",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    if audio {
        args.extend(["-map".into(), "0:a:0".into()]);
    }
    let video_args: &[&str] = match codec {
        LiveCaptureCodec::Ffv1 => &[
            "-c:v",
            "ffv1",
            "-level",
            "3",
            "-coder",
            "0",
            "-g",
            "1",
            "-slices",
            "16",
            "-slicecrc",
            "1",
        ],
        LiveCaptureCodec::Vp9 => &[
            "-c:v",
            "libvpx-vp9",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
            "-crf",
            "18",
            "-b:v",
            "0",
            "-row-mt",
            "1",
            "-tile-columns",
            "3",
        ],
        LiveCaptureCodec::Av1Nvenc => &[
            "-c:v",
            "av1_nvenc",
            "-preset",
            "p1",
            "-tune",
            "ll",
            "-rc",
            "constqp",
            "-qp",
            "16",
            "-surfaces",
            "16",
            "-zerolatency",
            "1",
            "-split_encode_mode",
            "forced",
        ],
        LiveCaptureCodec::Auto | LiveCaptureCodec::RawMkv | LiveCaptureCodec::Av1Sw => &[],
    };
    args.extend(video_args.iter().map(|s| (*s).to_string()));
    args.extend(
        [
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "iec61966-2-1",
            "-color_range",
            "tv",
        ]
        .into_iter()
        .map(String::from),
    );
    if audio {
        let audio_args: &[&str] = match codec {
            LiveCaptureCodec::Ffv1 => &["-c:a", "pcm_s16le"],
            LiveCaptureCodec::Vp9 | LiveCaptureCodec::Av1Nvenc => &["-c:a", "libopus", "-b:a", "256k"],
            LiveCaptureCodec::Auto | LiveCaptureCodec::RawMkv | LiveCaptureCodec::Av1Sw => &[],
        };
        args.extend(audio_args.iter().map(|s| (*s).to_string()));
    }
    let container = match codec.extension() {
        "webm" => "webm",
        _ => "matroska",
    };
    args.extend(["-f".into(), container.into(), out_path.display().to_string()]);
    args
}

#[cfg(not(any(target_os = "android", target_arch = "wasm32")))]
fn drain_capped(mut reader: impl std::io::Read, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 {
            break;
        }
        if out.len() < cap {
            let take = n.min(cap - out.len());
            out.extend_from_slice(&buf[..take]);
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------
// Dedicated encoder thread and A/V interleaver
// ---------------------------------------------------------------------------------------------------

struct EncoderThreadParams {
    backend: CaptureBackend,
    video_rx: Receiver<VideoWork>,
    audio_rx: Receiver<AudioWork>,
    shared: Arc<Mutex<SharedState>>,
    width: u32,
    height: u32,
    fps_num: u32,
    fps_den: u32,
    audio_enabled: bool,
    initial_audio_rate: u32,
}

fn run_encoder_thread(params: EncoderThreadParams) -> Result<u64, String> {
    let EncoderThreadParams {
        mut backend,
        video_rx,
        audio_rx,
        shared,
        width,
        height,
        fps_num,
        fps_den,
        audio_enabled,
        initial_audio_rate,
    } = params;
    let frame_ns = (u64::from(fps_den) * 1_000_000_000) / u64::from(fps_num.max(1));
    let frame_ns_i64 = i64::try_from(frame_ns).unwrap_or(i64::MAX);
    let mut audio_rate = initial_audio_rate.max(8_000);
    let mut audio_fifo: VecDeque<f32> = VecDeque::new();
    let mut audio_scratch: Vec<u8> = Vec::new();
    let mut audio_cursor_frames: u64 = 0;
    let mut pending_video: VecDeque<VideoWork> = VecDeque::new();
    let mut last_written_pts_ns: i64 = 0;
    let mut video_closed = false;
    let mut audio_closed = !audio_enabled;
    let mut last_video_pts_ns: i64 = 0;

    let drain_audio_nonblocking = |fifo: &mut VecDeque<f32>, rate: &mut u32, closed: &mut bool| {
        if *closed {
            return;
        }
        loop {
            match audio_rx.try_recv() {
                Ok(chunk) => {
                    if chunk.sample_rate > 0 {
                        *rate = chunk.sample_rate;
                    }
                    fifo.extend(chunk.samples);
                }
                Err(crossbeam_channel::TryRecvError::Empty) => break,
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    *closed = true;
                    break;
                }
            }
        }
    };

    let packet_frames_for = |rate: u32| -> usize { ((rate as usize) / 50).max(1) };
    let sample_pts_ns = |frames: u64, rate: u32| -> i64 {
        let ns = u128::from(frames) * 1_000_000_000 / u128::from(rate.max(1));
        i64::try_from(ns).unwrap_or(i64::MAX)
    };

    while !video_closed || !audio_closed || !pending_video.is_empty() {
        drain_audio_nonblocking(&mut audio_fifo, &mut audio_rate, &mut audio_closed);

        if !video_closed {
            match video_rx.try_recv() {
                Ok(work) => pending_video.push_back(work),
                Err(crossbeam_channel::TryRecvError::Empty) => {
                    if pending_video.is_empty() {
                        // Wait cleanly for the next video frame or audio chunk without busy spinning.
                        if audio_closed {
                            match video_rx.recv() {
                                Ok(work) => pending_video.push_back(work),
                                Err(_) => video_closed = true,
                            }
                        } else {
                            crossbeam_channel::select! {
                                recv(video_rx) -> msg => match msg {
                                    Ok(work) => pending_video.push_back(work),
                                    Err(_) => video_closed = true,
                                },
                                recv(audio_rx) -> msg => match msg {
                                    Ok(chunk) => {
                                        if chunk.sample_rate > 0 {
                                            audio_rate = chunk.sample_rate;
                                        }
                                        audio_fifo.extend(chunk.samples);
                                    }
                                    Err(_) => audio_closed = true,
                                }
                            }
                        }
                        drain_audio_nonblocking(&mut audio_fifo, &mut audio_rate, &mut audio_closed);
                    }
                }
                Err(crossbeam_channel::TryRecvError::Disconnected) => video_closed = true,
            }
        } else if !audio_closed {
            match audio_rx.recv() {
                Ok(chunk) => {
                    if chunk.sample_rate > 0 {
                        audio_rate = chunk.sample_rate;
                    }
                    audio_fifo.extend(chunk.samples);
                }
                Err(_) => audio_closed = true,
            }
        }

        let pkt_frames = packet_frames_for(audio_rate);

        // Interleave ready video frames with preceding 20 ms audio packets.
        while let Some(front) = pending_video.front() {
            let v_pts = front.frame.meta.pts_ns.max(last_written_pts_ns);
            let audio_avail_end_ns =
                sample_pts_ns(audio_cursor_frames + (audio_fifo.len() / 2) as u64, audio_rate);
            // If audio is still running and behind this video frame, hold briefly (up to 2 frames)
            // so matching audio packets arrive before the video block is muxed.
            if audio_enabled
                && !audio_closed
                && !video_closed
                && audio_avail_end_ns < v_pts
                && pending_video.len() < MAX_PENDING_VIDEO_SYNC
            {
                break;
            }

            // Emit all 20 ms audio packets whose timestamp precedes this video frame.
            while audio_enabled && audio_fifo.len() >= pkt_frames * 2 {
                let a_pts = sample_pts_ns(audio_cursor_frames, audio_rate);
                if a_pts / 1_000_000 >= v_pts / 1_000_000 {
                    break;
                }
                let mux_pts = a_pts.max(last_written_pts_ns);
                let chunk: Vec<f32> = audio_fifo.drain(..pkt_frames * 2).collect();
                let bytes = backend.write_audio_pcm_f32(mux_pts, &chunk, &mut audio_scratch)?;
                last_written_pts_ns = mux_pts;
                audio_cursor_frames += pkt_frames as u64;
                let mut s = lock_state(&shared);
                if bytes > 0 {
                    s.bytes_written = bytes;
                }
                s.last_audio_pts_ns = mux_pts;
            }

            let Some(work) = pending_video.pop_front() else {
                break;
            };
            let _span = tracing::debug_span!(target: "regia_media", "live_capture_encode_frame").entered();
            let started = Instant::now();
            let i420 = match work.frame.meta.pixel_format {
                CapturePixelFormat::I420 => work.frame.pixels,
                CapturePixelFormat::Rgba8 => {
                    let converted = rgba_to_i420(&work.frame.pixels, width, height)
                        .ok_or_else(|| format!("RGBA frame size mismatch for {width}x{height}"))?;
                    if let Some(pool) = work.pool.as_ref() {
                        pool.give(work.frame.pixels);
                    }
                    converted
                }
            };
            let write_pts = work.frame.meta.pts_ns.max(last_written_pts_ns);
            let recycle_pool = (work.frame.meta.pixel_format == CapturePixelFormat::I420)
                .then_some(work.pool)
                .flatten();
            let bytes = backend.write_video_i420(write_pts, &i420)?;
            if let Some(pool) = recycle_pool {
                pool.give(i420);
            }
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            last_written_pts_ns = write_pts;
            last_video_pts_ns = write_pts;

            let mut s = lock_state(&shared);
            s.frames_encoded += 1;
            s.encode_ms_total += elapsed_ms;
            if elapsed_ms > s.encode_ms_max {
                s.encode_ms_max = elapsed_ms;
            }
            if bytes > 0 {
                s.bytes_written = bytes;
            }
            s.last_video_pts_ns = write_pts;
            if audio_enabled && (audio_cursor_frames > 0 || !audio_fifo.is_empty()) {
                let video_end_ns = write_pts.saturating_add(frame_ns_i64);
                let audio_end_ns =
                    sample_pts_ns(audio_cursor_frames + (audio_fifo.len() / 2) as u64, audio_rate);
                // Measure audio lag on every frame, and measure audio lead only at the head of the
                // video queue so already-queued future audio chunks do not look like drift against
                // an earlier buffered video frame.
                let at_video_head = pending_video.is_empty() && video_rx.is_empty();
                let sync_offset_ns = if audio_end_ns < write_pts {
                    write_pts - audio_end_ns
                } else if at_video_head {
                    (video_end_ns - audio_end_ns).abs()
                } else {
                    0
                };
                let sync_offset_ms = sync_offset_ns as f64 / 1_000_000.0;
                s.av_sync_offset_ms = sync_offset_ms;
                if sync_offset_ms > s.max_av_sync_offset_ms {
                    s.max_av_sync_offset_ms = sync_offset_ms;
                }
            }
        }
    }

    // Flush any remaining audio packets (including trailing partial packet < 20 ms).
    if audio_enabled {
        let pkt_frames = packet_frames_for(audio_rate);
        while !audio_fifo.is_empty() {
            let take_frames = (audio_fifo.len() / 2).min(pkt_frames);
            if take_frames == 0 {
                break;
            }
            let a_pts = sample_pts_ns(audio_cursor_frames, audio_rate).max(last_written_pts_ns);
            let chunk: Vec<f32> = audio_fifo.drain(..take_frames * 2).collect();
            let bytes = backend.write_audio_pcm_f32(a_pts, &chunk, &mut audio_scratch)?;
            last_written_pts_ns = a_pts;
            audio_cursor_frames += take_frames as u64;
            let mut s = lock_state(&shared);
            if bytes > 0 {
                s.bytes_written = bytes;
            }
            s.last_audio_pts_ns = a_pts;
        }
    }

    let video_dur_ns = (last_video_pts_ns.max(0) as u64).saturating_add(frame_ns);
    let audio_dur_ns = if audio_enabled {
        sample_pts_ns(audio_cursor_frames, audio_rate).max(0) as u64
    } else {
        0
    };
    if audio_enabled && audio_cursor_frames > 0 {
        let end_diff_ms = video_dur_ns.abs_diff(audio_dur_ns) as f64 / 1_000_000.0;
        let mut s = lock_state(&shared);
        s.av_sync_offset_ms = end_diff_ms;
        if end_diff_ms > s.max_av_sync_offset_ms {
            s.max_av_sync_offset_ms = end_diff_ms;
        }
    }
    backend.finish(video_dur_ns.max(audio_dur_ns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::container::{Demuxer, MkvDemuxer};
    use crate::encode::{frame_time_ns, i420_bytes};
    use regia_render::ReadbackFrameMeta;

    #[test]
    fn patented_codecs_and_containers_are_refused() {
        for bad in ["h264", "hevc", "h265", "prores", "dnxhr", "aac", "mp3", "libx264"] {
            assert_eq!(
                LiveCaptureCodec::parse(bad).err().map(|e| e.code),
                Some("capture_codec_patented"),
                "codec {bad} must be refused"
            );
        }
        assert_eq!(
            LiveCaptureCodec::parse("unknown_codec").err().map(|e| e.code),
            Some("capture_codec_unknown")
        );
        for ext in ["out.mp4", "out.mov", "out.avi", "out.ts"] {
            assert_eq!(
                resolve_output_path(Path::new(ext), LiveCaptureCodec::RawMkv)
                    .err()
                    .map(|e| e.code),
                Some("capture_container_unsupported"),
                "container {ext} must be refused"
            );
        }
        assert_eq!(
            resolve_output_path(Path::new("take1"), LiveCaptureCodec::RawMkv).expect("ext"),
            PathBuf::from("take1.mkv")
        );
        assert_eq!(
            resolve_output_path(Path::new("take1"), LiveCaptureCodec::Av1Nvenc).expect("ext"),
            PathBuf::from("take1.webm")
        );
    }

    #[test]
    fn raw_mkv_session_writes_valid_interleaved_av_file_with_zero_drops() {
        let dir = regia_test_utils::unique_temp_dir("live-capture-raw-mkv");
        let out = dir.join("take.mkv");
        let (w, h, fps, rate) = (64, 48, 60, 48_000);
        let session = LiveCaptureSession::start(LiveCaptureConfig {
            output_path: out.clone(),
            width: w,
            height: h,
            fps_num: fps,
            fps_den: 1,
            codec: LiveCaptureCodec::RawMkv,
            audio: true,
            audio_sample_rate: rate,
            queue_depth: 32,
            pacing: LiveCapturePacing::Fixed,
            fail_on_drop: true,
            encode_settings: EncodeSettings::default(),
        })
        .expect("start raw_mkv");

        let frames = 30u64;
        let samples_per_frame = (rate / fps) as usize;
        let pool = Arc::new(FrameBufferPool::new(4));
        for k in 0..frames {
            let pts_ns = frame_time_ns(k, fps, 1);
            session.note_frame_captured();
            // Audio chunk for this frame (1 kHz tone on flashes k == 0, 15, silence otherwise).
            let mut audio = Vec::with_capacity(samples_per_frame * 2);
            for s in 0..samples_per_frame {
                let sample = if k == 0 || k == 15 {
                    let phase = (s as f32) * 1000.0 / (rate as f32);
                    (std::f32::consts::TAU * phase).sin() * 0.5
                } else {
                    0.0
                };
                audio.push(sample);
                audio.push(sample);
            }
            session.push_audio(rate, audio, 0, k, pts_ns);
            let mut yuv = pool.take(i420_bytes(w, h));
            yuv.resize(i420_bytes(w, h), 128);
            yuv.fill(128);
            // Flash white luma on frames 0 and 15.
            let luma = if k == 0 || k == 15 { 235 } else { 16 };
            yuv[..(w * h) as usize].fill(luma);
            let frame = CapturedFrame {
                meta: ReadbackFrameMeta {
                    frame_index: k,
                    pts_ns,
                    width: w,
                    height: h,
                    pixel_format: CapturePixelFormat::I420,
                },
                pixels: yuv,
            };
            assert_eq!(
                session.try_push_video(frame, Some(Arc::clone(&pool))),
                PushVideoResult::Queued
            );
        }

        let report = session.stop(None);
        assert!(report.ok, "zero-drop capture succeeds: {report:?}");
        assert_eq!(report.stats.frames_encoded, frames);
        assert_eq!(report.stats.dropped_frames, 0);
        assert!(report.failure_report.is_none());
        assert!(
            !pool.is_empty(),
            "encoder thread must recycle pooled I420 frame buffers"
        );
        assert!(
            report.stats.max_av_sync_offset_ms < 16.67,
            "A/V sync within one frame: {}",
            report.stats.max_av_sync_offset_ms
        );

        // Validate through regia_media::validate and verify flash + beep timestamps align < 1 frame.
        let file = File::open(&out).expect("open mkv");
        let clip = crate::validate(file).expect("valid matroska");
        assert_eq!((clip.width, clip.height), (w, h));
        assert_eq!(clip.tracks.len(), 2);

        let mut demux = MkvDemuxer::open(File::open(&out).expect("reopen")).expect("demux");
        let _ = demux.probe().expect("probe");
        let mut video_flashes_ms = Vec::new();
        let mut audio_beeps_ms = Vec::new();
        let mut pcm_stereo: Vec<f32> = Vec::new();
        while let Some(pkt) = demux.next_packet().expect("pkt") {
            if pkt.track == VIDEO_TRACK && pkt.data.first().copied() == Some(235) {
                video_flashes_ms.push(pkt.pts_ns as f64 / 1_000_000.0);
            } else if pkt.track == AUDIO_TRACK {
                let mut peak = 0.0f32;
                for bytes in pkt.data.as_chunks::<4>().0 {
                    let s = f32::from_le_bytes(*bytes);
                    pcm_stereo.push(s);
                    peak = peak.max(s.abs());
                }
                if peak > 0.25 {
                    audio_beeps_ms.push(pkt.pts_ns as f64 / 1_000_000.0);
                }
            }
        }
        assert_eq!(video_flashes_ms.len(), 2);
        assert!(audio_beeps_ms.len() >= 2);
        assert!(
            (video_flashes_ms[0] - audio_beeps_ms[0]).abs() < 16.67,
            "flash 0 sync: video={} audio={}",
            video_flashes_ms[0],
            audio_beeps_ms[0]
        );
        let second_audio = audio_beeps_ms
            .iter()
            .copied()
            .find(|t| *t >= 200.0)
            .expect("second beep");
        assert!(
            (video_flashes_ms[1] - second_audio).abs() < 16.67,
            "flash 15 sync: video={} audio={}",
            video_flashes_ms[1],
            second_audio
        );
        // Sample-accurate onset check for flash 15 (250.0 ms): first active sample past 100 ms.
        let search_start_frame = (rate / 10) as usize;
        let onset_frame = (search_start_frame..pcm_stereo.len() / 2)
            .find(|&f| pcm_stereo[f * 2].abs() > 0.05)
            .expect("sample onset for flash 15");
        let onset_ms = onset_frame as f64 * 1000.0 / f64::from(rate);
        assert!(
            (onset_ms - video_flashes_ms[1]).abs() < 1.0,
            "sample-accurate flash 15 A/V sync: video={} ms audio_onset={} ms",
            video_flashes_ms[1],
            onset_ms
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_frames_produce_hard_failure_report() {
        let dir = regia_test_utils::unique_temp_dir("live-capture-drop-fail");
        let out = dir.join("dropped.mkv");
        let session = LiveCaptureSession::start(LiveCaptureConfig {
            output_path: out,
            width: 32,
            height: 32,
            fps_num: 60,
            fps_den: 1,
            codec: LiveCaptureCodec::RawMkv,
            audio: false,
            audio_sample_rate: 48_000,
            queue_depth: 2,
            pacing: LiveCapturePacing::Fixed,
            fail_on_drop: true,
            encode_settings: EncodeSettings::default(),
        })
        .expect("start");
        session.record_drop(
            DropCause::ReadbackRing,
            3,
            50_000_000,
            "simulated full ring".into(),
        );
        let report = session.stop(None);
        assert!(!report.ok);
        assert_eq!(report.status, "failed");
        assert_eq!(report.error_code.as_deref(), Some("capture_frames_dropped"));
        let fail = report.failure_report.expect("failure report");
        assert_eq!(fail.dropped_frames, 1);
        assert_eq!(fail.drops.readback_ring, 1);
        assert_eq!(fail.events.len(), 1);
        assert_eq!(fail.events[0].cause, DropCause::ReadbackRing);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_args_stay_royalty_free_and_bt709_tagged() {
        let ffv1 = build_ffmpeg_live_args(LiveCaptureCodec::Ffv1, true, Path::new("take.mkv.part"));
        assert!(ffv1.windows(2).any(|w| w == ["-c:v", "ffv1"]));
        assert!(ffv1.windows(2).any(|w| w == ["-c:a", "pcm_s16le"]));
        assert!(ffv1.windows(2).any(|w| w == ["-colorspace", "bt709"]));

        let av1 = build_ffmpeg_live_args(LiveCaptureCodec::Av1Nvenc, true, Path::new("take.webm.part"));
        assert!(av1.windows(2).any(|w| w == ["-probesize", "32768"]));
        assert!(av1.windows(2).any(|w| w == ["-analyzeduration", "0"]));
        assert!(av1.windows(2).any(|w| w == ["-fflags", "nobuffer"]));
        assert!(av1.windows(2).any(|w| w == ["-c:v", "av1_nvenc"]));
        assert!(av1.windows(2).any(|w| w == ["-zerolatency", "1"]));
        assert!(av1.windows(2).any(|w| w == ["-c:a", "libopus"]));
        assert!(av1.windows(2).any(|w| w == ["-f", "webm"]));

        let vp9 = build_ffmpeg_live_args(LiveCaptureCodec::Vp9, false, Path::new("take.webm.part"));
        assert!(vp9.windows(2).any(|w| w == ["-c:v", "libvpx-vp9"]));
        assert!(!vp9.iter().any(|a| a == "-c:a"));
    }
}
