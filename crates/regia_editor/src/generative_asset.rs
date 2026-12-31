// SPDX-License-Identifier: MPL-2.0
//! User-configured model-provider texture staging, off-thread PNG validation,
//! global undoable publication, and session history (spec 138, ADR-14231).

use std::collections::VecDeque;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use regia_agent::LocalReply;
use regia_agent::protocol::{INVALID_PARAMS, Response, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::command::{CommandTouch, EditorCommand, UndoStack};
use crate::notifications::NotificationLevel;
use crate::tools::host::{ToolHost, ToolStatus};

/// Maximum accepted PNG file size in bytes (16 MiB).
pub const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
/// Maximum accepted PNG width or height in pixels.
pub const MAX_PNG_SIDE: u32 = 4096;
/// Maximum preview thumbnail width or height in pixels computed during validation.
pub const MAX_PREVIEW_SIDE: u32 = 512;
/// Maximum in-session history entries retained per open project.
pub const MAX_HISTORY_ENTRIES: usize = 64;
/// Upper bound on file size for tiny inline validation (< 0.05 ms); larger files use a worker.
pub const INLINE_VALIDATE_MAX_BYTES: u64 = 64 * 1024;
/// Upper bound on pixel dimensions for tiny inline validation; larger images use a worker.
pub const INLINE_VALIDATE_MAX_SIDE: u32 = 128;
/// Notification center source identifier for generative asset notices.
pub const NOTIFICATION_SOURCE: &str = "generative_asset";
/// `editor.tool_call` budget for a provider start and for each later job poll.
/// This is `MAX_CALL_TIMEOUT` (10 minutes), not a fixed 120 second deadline.
const PROVIDER_CALL_TIMEOUT_MS: u64 = 600_000;

type Handler = fn(&mut World, &Value) -> Result<Value, RpcError>;

/// Configured external provider tool, method and model identifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderConfig {
    /// External editor tool id declared in `<id>.tool.toml`.
    pub tool: String,
    /// Provider method name dispatched through `editor.tool_call`.
    pub method: String,
    /// Model identifier forwarded to the provider (never credentials).
    pub model: String,
}

/// High-level workflow phase for the generative asset session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GenerativePhase {
    /// No request or staged texture is active.
    #[default]
    Idle,
    /// Waiting on the external provider tool reply.
    WaitingProvider,
    /// Background worker is validating, preview-thumbnailing and canonicalizing the PNG.
    Validating,
    /// Validated canonical RGBA8 PNG is staged in memory for user review.
    Staged,
    /// The last request or validation failed with an error code.
    Failed,
}

impl GenerativePhase {
    /// Detailed phase identifier reported in `status.phase`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::WaitingProvider => "provider",
            Self::Validating => "validating",
            Self::Staged => "staged",
            Self::Failed => "failed",
        }
    }

    /// Coarse spec-138 state identifier reported in `status.state`.
    #[must_use]
    pub const fn wire_state(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::WaitingProvider | Self::Validating => "pending",
            Self::Staged => "staged",
            Self::Failed => "failed",
        }
    }
}

/// Discrete step reported by the background PNG validation worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ValidationStep {
    /// Reading bounded file bytes from `.regia/generative/`.
    ReadingFile = 0,
    /// Decoding and checking PNG header, static flag and bounds.
    DecodingPng = 1,
    /// Building the bounded RGBA8 preview thumbnail.
    BuildingPreview = 2,
    /// Re-encoding canonical RGBA8 PNG and computing the BLAKE3 digest.
    EncodingCanonical = 3,
    /// Validation completed.
    Complete = 4,
}

impl ValidationStep {
    fn from_u8(raw: u8) -> Self {
        match raw {
            0 => Self::ReadingFile,
            1 => Self::DecodingPng,
            2 => Self::BuildingPreview,
            3 => Self::EncodingCanonical,
            _ => Self::Complete,
        }
    }

    /// Approximate progress fraction in `0.0..=1.0`.
    #[must_use]
    pub const fn fraction(self) -> f32 {
        match self {
            Self::ReadingFile => 0.15,
            Self::DecodingPng => 0.40,
            Self::BuildingPreview => 0.65,
            Self::EncodingCanonical => 0.85,
            Self::Complete => 1.0,
        }
    }
}

/// Pre-decoded bounded RGBA8 thumbnail attached to a [`StagedAsset`] so UI rendering never
/// decodes PNG bytes or uploads oversized textures on the main thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedPreview {
    /// Preview width in pixels (`1..=MAX_PREVIEW_SIDE`).
    pub width: u32,
    /// Preview height in pixels (`1..=MAX_PREVIEW_SIDE`).
    pub height: u32,
    /// Unpremultiplied RGBA8 pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// Immutable canonical PNG and metadata held in review staging.
#[derive(Clone, Debug)]
pub struct StagedAsset {
    /// Canonical re-encoded RGBA8 PNG bytes.
    pub png: Vec<u8>,
    /// Hex BLAKE3 digest of `png`.
    pub digest: String,
    /// Full texture width in pixels.
    pub width: u32,
    /// Full texture height in pixels.
    pub height: u32,
    /// Bounded preview thumbnail computed off-thread during staging.
    pub preview: StagedPreview,
    /// Provider configuration that produced this image.
    pub provider: ProviderConfig,
    /// Seed sent to the provider.
    pub seed: u64,
    /// Hex BLAKE3 digest of the prompt (raw prompt text is never retained).
    pub prompt_hash: String,
    /// Provider-supplied license label shown for user review.
    pub license: String,
}

/// Outcome recorded in [`GenerativeHistoryEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryOutcome {
    /// Reviewed and published to `assets/generated/<name>/`.
    Accepted,
    /// Request or staged result was discarded by the user or agent.
    Discarded,
    /// Provider call or PNG validation failed.
    Failed,
}

impl HistoryOutcome {
    /// Lowercase wire string for JSON serialization.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Discarded => "discarded",
            Self::Failed => "failed",
        }
    }
}

/// Bounded in-session log entry for a completed generative asset attempt.
/// Never stores raw prompt text or provider credentials.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GenerativeHistoryEntry {
    /// Monotonic per-session sequence number starting at 1.
    pub seq: u64,
    /// Terminal outcome of the attempt.
    pub outcome: HistoryOutcome,
    /// Provider tool id.
    pub provider_tool: String,
    /// Provider method name.
    pub provider_method: String,
    /// Model identifier.
    pub model: String,
    /// Seed sent to the provider.
    pub seed: u64,
    /// Hex BLAKE3 digest of the prompt.
    pub prompt_hash: String,
    /// Provider license label when a result was staged.
    pub license: Option<String>,
    /// Image width when a result was staged.
    pub width: Option<u32>,
    /// Image height when a result was staged.
    pub height: Option<u32>,
    /// Hex BLAKE3 digest of canonical PNG bytes when staged.
    pub digest: Option<String>,
    /// Project-relative published PNG path on acceptance.
    pub asset_path: Option<String>,
    /// Published asset id string on acceptance.
    pub asset_id: Option<String>,
    /// Machine-readable error code on failure.
    pub error_code: Option<String>,
}

impl GenerativeHistoryEntry {
    fn to_json(&self) -> Value {
        let mut obj = json!({
            "seq": self.seq,
            "outcome": self.outcome.as_str(),
            "tool": self.provider_tool,
            "method": self.provider_method,
            "model": self.model,
            "seed": self.seed,
            "prompt_hash": self.prompt_hash,
        });
        if let Some(license) = &self.license {
            obj["license"] = json!(license);
        }
        if let (Some(width), Some(height)) = (self.width, self.height) {
            obj["width"] = json!(width);
            obj["height"] = json!(height);
        }
        if let Some(digest) = &self.digest {
            obj["digest"] = json!(digest);
        }
        if let Some(asset_path) = &self.asset_path {
            obj["asset_path"] = json!(asset_path);
        }
        if let Some(asset_id) = &self.asset_id {
            obj["asset_id"] = json!(asset_id);
        }
        if let Some(error_code) = &self.error_code {
            obj["error_code"] = json!(error_code);
        }
        obj
    }
}

/// One declared method on a discovered external tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredProviderMethod {
    /// Method name (for example `texture.generate`).
    pub name: String,
    /// One-line description from the tool manifest.
    pub description: String,
    /// Permission name declared by the tool manifest.
    pub permission: String,
}

/// One valid discovered external tool that declares callable methods.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredProviderTool {
    /// Tool identifier (`<id>.tool.toml`).
    pub id: String,
    /// Display title from the tool manifest.
    pub title: String,
    /// Whether the tool process is currently running in the Tools host.
    pub running: bool,
    /// Methods declared under `[[provides]]`.
    pub methods: Vec<DiscoveredProviderMethod>,
}

struct Pending {
    receiver: crossbeam_channel::Receiver<Response>,
    provider: ProviderConfig,
    seed: u64,
    prompt_hash: String,
    /// A quote asks for an estimate and does not stage a texture.
    quote: bool,
}

/// A provider that answered `{"pending": "<job>"}` and has not returned pixels yet.
#[derive(Clone)]
struct ProviderJob {
    id: String,
    provider: ProviderConfig,
    seed: u64,
    prompt_hash: String,
}

struct Validating {
    receiver: crossbeam_channel::Receiver<Result<StagedAsset, RpcError>>,
    cancel: Arc<AtomicBool>,
    step: Arc<AtomicU8>,
    provider: ProviderConfig,
    seed: u64,
    prompt_hash: String,
}

/// Session-local model-provider state for the currently open project.
/// Switching projects drops configuration, pending work, staged bytes and history.
#[derive(Resource, Default)]
pub struct GenerativeSession {
    root: Option<PathBuf>,
    requested_root: Option<PathBuf>,
    provider: Option<ProviderConfig>,
    pending: Option<Pending>,
    /// Set when the provider asked the editor to poll a job. Cleared when pixels arrive or the request is dropped.
    provider_job: Option<ProviderJob>,
    /// The tick that recorded `provider_job` does not poll it; the next tick does.
    skip_job_poll: bool,
    validating: Option<Validating>,
    staged: Option<StagedAsset>,
    error: Option<String>,
    history: VecDeque<GenerativeHistoryEntry>,
    next_seq: u64,
    /// Last provider estimate from `quote`. Display only; start does not send it.
    quote: Option<crate::agent_usage::QuoteEstimate>,
}

impl GenerativeSession {
    /// Current workflow phase.
    #[must_use]
    pub fn phase(&self) -> GenerativePhase {
        if self.pending.is_some() || self.provider_job.is_some() {
            GenerativePhase::WaitingProvider
        } else if self.validating.is_some() {
            GenerativePhase::Validating
        } else if self.staged.is_some() {
            GenerativePhase::Staged
        } else if self.error.is_some() {
            GenerativePhase::Failed
        } else {
            GenerativePhase::Idle
        }
    }

    /// Configured external provider, if any.
    #[must_use]
    pub fn provider(&self) -> Option<&ProviderConfig> {
        self.provider.as_ref()
    }

    /// Staged immutable texture ready for review, if any.
    #[must_use]
    pub fn staged(&self) -> Option<&StagedAsset> {
        self.staged.as_ref()
    }

    /// Last machine-readable error code when in [`GenerativePhase::Failed`].
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Current background validation progress in `0.0..=1.0`, if validating.
    #[must_use]
    pub fn validation_progress(&self) -> Option<f32> {
        self.validating
            .as_ref()
            .map(|v| ValidationStep::from_u8(v.step.load(Ordering::Relaxed)).fraction())
    }

    /// Current canonical project root bound to this session.
    #[must_use]
    pub fn project_root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Chronological in-session history entries (oldest first, capped at [`MAX_HISTORY_ENTRIES`]).
    pub fn history(&self) -> impl ExactSizeIterator<Item = &GenerativeHistoryEntry> + DoubleEndedIterator {
        self.history.iter()
    }

    /// Number of recorded in-session history entries.
    #[must_use]
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    fn is_busy(&self) -> bool {
        self.pending.is_some()
            || self.provider_job.is_some()
            || self.validating.is_some()
            || self.staged.is_some()
    }

    fn push_history(&mut self, mut entry: GenerativeHistoryEntry) {
        self.next_seq = self.next_seq.saturating_add(1);
        entry.seq = self.next_seq;
        while self.history.len() >= MAX_HISTORY_ENTRIES {
            self.history.pop_front();
        }
        self.history.push_back(entry);
    }

    fn cancel_validating(&mut self) -> Option<Validating> {
        if let Some(v) = self.validating.take() {
            v.cancel.store(true, Ordering::Relaxed);
            Some(v)
        } else {
            None
        }
    }
}

/// Separate view-state resource for the Generative assets window (never recorded on `UndoStack`).
#[derive(Resource, Default)]
pub struct GenerativeWindowState {
    /// Whether the Generative assets window is currently visible.
    pub open: bool,
    /// Draft provider tool id input.
    pub tool: String,
    /// Draft provider method input.
    pub method: String,
    /// Draft provider model input.
    pub model: String,
    /// Draft generation prompt (kept in memory only; never persisted).
    pub prompt: String,
    /// Draft seed value.
    pub seed: u64,
    /// Draft target asset name for acceptance.
    pub name: String,
    /// Last inline status message for the form.
    pub message: String,
    preview: Option<(String, egui::TextureHandle)>,
    last_tick_frame: Option<u64>,
    last_action_frame: Option<u64>,
    /// Discovered provider tools, refreshed once per frame for the picker.
    providers: Vec<DiscoveredProviderTool>,
    /// Review confirmation for the staged digest in `reviewed_digest`.
    reviewed: bool,
    reviewed_digest: Option<String>,
    /// Shows the preview at one image pixel per physical pixel instead of fitting it.
    actual_pixels: bool,
    /// Machine-readable error code for the last refused window action, resolved live on draw.
    last_error_code: Option<String>,
    /// Canonical project root last seen by the window, used to clear stale refusal errors.
    last_project: Option<PathBuf>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Params {
    action: Option<String>,
    tool: Option<String>,
    method: Option<String>,
    model: Option<String>,
    clear: bool,
    prompt: Option<String>,
    seed: u64,
    name: Option<String>,
    confirm: bool,
    seq: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProviderOutput {
    path: String,
    license: String,
}

struct ValidatedOutputPath {
    full_path: PathBuf,
    file_len: u64,
    license: String,
}

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        code,
        message,
        "see book/agents/generative-assets.md",
    )
}

fn error_code_of(error: &RpcError) -> String {
    error
        .data
        .as_ref()
        .and_then(|v| v.get("code"))
        .and_then(Value::as_str)
        .map_or_else(|| "generative_provider_failed".to_owned(), str::to_owned)
}

fn sync_project(world: &World, session: &mut GenerativeSession) {
    let requested = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.as_deref());
    if session.requested_root.as_deref() == requested {
        return;
    }
    let root = requested.and_then(|path| path.canonicalize().ok());
    let requested_root = requested.map(Path::to_path_buf);
    if session.root != root {
        let _ = session.cancel_validating();
        *session = GenerativeSession {
            root,
            requested_root,
            ..GenerativeSession::default()
        };
    } else {
        session.requested_root = requested_root;
    }
}

fn status_json(session: &GenerativeSession, window_open: bool) -> Value {
    let phase = session.phase();
    let mut result = json!({
        "configured": session.provider.is_some(),
        "state": phase.wire_state(),
        "phase": phase.as_str(),
        "window_open": window_open,
        "history_count": session.history.len(),
    });
    if let Some(progress) = session.validation_progress() {
        result["progress"] = json!(progress);
    }
    if let Some(provider) = &session.provider {
        result["provider"] = json!({
            "tool": provider.tool,
            "method": provider.method,
            "model": provider.model,
        });
    }
    if let Some(job) = &session.provider_job {
        result["job"] = json!(job.id);
    }
    if let Some(staged) = &session.staged {
        result["asset"] = json!({
            "width": staged.width,
            "height": staged.height,
            "preview_width": staged.preview.width,
            "preview_height": staged.preview.height,
            "bytes": staged.png.len(),
            "digest": staged.digest,
            "license": staged.license,
            "seed": staged.seed,
            "model": staged.provider.model,
        });
    }
    if let Some(error) = &session.error {
        result["error"] = json!(error);
    }
    if let Some(estimate) = &session.quote {
        let mut object = json!({
            "amount": estimate.amount.canonical(),
            "currency": estimate.currency,
            "text": estimate.sentence(),
        });
        if let Some(note) = &estimate.note {
            object["note"] = json!(note);
        }
        result["estimate"] = object;
    }
    result
}

fn short(value: Option<String>) -> Result<String, RpcError> {
    value
        .filter(|s| !s.trim().is_empty() && s.len() <= 128 && !s.chars().any(char::is_control))
        .ok_or_else(|| {
            bad(
                "generative_bad_params",
                "tool, method and model must each contain 1–128 printable bytes",
            )
        })
}

fn no_links(root: &Path, relative: &Path) -> Result<(), RpcError> {
    let mut current = root.to_path_buf();
    for part in relative.components() {
        current.push(part);
        if current
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Err(bad("generative_bad_path", "symbolic links are not accepted"));
        }
    }
    Ok(())
}

/// Builds a bounded RGBA8 preview thumbnail (at most [`MAX_PREVIEW_SIDE`] pixels per side,
/// preserving aspect ratio) using integer area-averaging over each output pixel's source box.
/// Returns an empty preview when `width` or `height` is zero or `rgba.len() < width * height * 4`.
/// When `rgba` is larger than `width * height * 4`, only the leading `width * height * 4` bytes are used.
#[must_use]
pub fn build_preview(rgba: &[u8], width: u32, height: u32) -> StagedPreview {
    let Some(expected_len) = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
    else {
        return StagedPreview {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
    };
    if width == 0 || height == 0 || rgba.len() < expected_len {
        return StagedPreview {
            width: 0,
            height: 0,
            rgba: Vec::new(),
        };
    }
    let rgba = &rgba[..expected_len];
    if width <= MAX_PREVIEW_SIDE && height <= MAX_PREVIEW_SIDE {
        return StagedPreview {
            width,
            height,
            rgba: rgba.to_vec(),
        };
    }
    let max_side = u64::from(MAX_PREVIEW_SIDE);
    let w = u64::from(width);
    let h = u64::from(height);
    let (preview_w, preview_h) = if width >= height {
        let ph = ((h * max_side + w / 2) / w).clamp(1, max_side) as u32;
        (MAX_PREVIEW_SIDE, ph)
    } else {
        let pw = ((w * max_side + h / 2) / h).clamp(1, max_side) as u32;
        (pw, MAX_PREVIEW_SIDE)
    };
    let pw_u64 = u64::from(preview_w);
    let ph_u64 = u64::from(preview_h);
    let mut out = Vec::with_capacity(preview_w as usize * preview_h as usize * 4);
    for oy in 0..preview_h {
        let y0 = (u64::from(oy) * h / ph_u64) as u32;
        let y1 = (((u64::from(oy) + 1) * h) / ph_u64).max(u64::from(y0) + 1).min(h) as u32;
        for ox in 0..preview_w {
            let x0 = (u64::from(ox) * w / pw_u64) as u32;
            let x1 = (((u64::from(ox) + 1) * w) / pw_u64).max(u64::from(x0) + 1).min(w) as u32;
            let mut sum = [0u64; 4];
            let mut count = 0u64;
            for sy in y0..y1 {
                let row = sy as usize * width as usize;
                for sx in x0..x1 {
                    let idx = (row + sx as usize) * 4;
                    if let Some(px) = rgba.get(idx..idx + 4) {
                        sum[0] += u64::from(px[0]);
                        sum[1] += u64::from(px[1]);
                        sum[2] += u64::from(px[2]);
                        sum[3] += u64::from(px[3]);
                        count += 1;
                    }
                }
            }
            let denom = count.max(1);
            let half = denom / 2;
            out.push(((sum[0] + half) / denom) as u8);
            out.push(((sum[1] + half) / denom) as u8);
            out.push(((sum[2] + half) / denom) as u8);
            out.push(((sum[3] + half) / denom) as u8);
        }
    }
    StagedPreview {
        width: preview_w,
        height: preview_h,
        rgba: out,
    }
}

/// Validates provider JSON output, license bounds and project-relative PNG path without reading
/// the image payload.
fn validate_output_path(root: &Path, result: Value) -> Result<ValidatedOutputPath, RpcError> {
    let output: ProviderOutput = serde_json::from_value(result).map_err(|_| {
        bad(
            "generative_bad_output",
            "provider must return only path and license",
        )
    })?;
    if output.license.trim().is_empty()
        || output.license.len() > 256
        || output.license.chars().any(char::is_control)
    {
        return Err(bad(
            "generative_bad_output",
            "provider license must contain 1–256 printable bytes",
        ));
    }
    let relative = regia_core::project_path::check_relative(&output.path)
        .map_err(|_| bad("generative_bad_path", "provider output must be project-relative"))?;
    if !relative.starts_with(Path::new(".regia/generative"))
        || relative.extension().is_none_or(|e| e != "png")
    {
        return Err(bad(
            "generative_bad_path",
            "provider output must be a PNG under .regia/generative/",
        ));
    }
    no_links(root, &relative)?;
    let full_path = regia_core::project_path::resolve_read(root, &output.path).map_err(|_| {
        bad(
            "generative_bad_path",
            "provider output must remain inside the project",
        )
    })?;
    let meta = std::fs::symlink_metadata(&full_path).map_err(|_| {
        bad(
            "generative_bad_output",
            "provider PNG is missing or exceeds 16 MiB",
        )
    })?;
    if meta.file_type().is_symlink() {
        return Err(bad("generative_bad_path", "symbolic links are not accepted"));
    }
    if !meta.is_file() {
        return Err(bad(
            "generative_bad_path",
            "provider output must be a regular file",
        ));
    }
    if meta.len() > MAX_PNG_BYTES as u64 {
        return Err(bad(
            "generative_bad_output",
            "provider PNG is missing or exceeds 16 MiB",
        ));
    }
    Ok(ValidatedOutputPath {
        full_path,
        file_len: meta.len(),
        license: output.license,
    })
}

/// Peeks the 24-byte PNG IHDR header to check whether the image is tiny enough for inline
/// validation without risking a frame hitch on a compressed 4K PNG.
fn peek_png_dimensions(path: &Path) -> Option<(u32, u32)> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut file = regia_agent::confined_fs::open(path).ok()?;
    let mut head = [0u8; 24];
    file.read_exact(&mut head).ok()?;
    if head[..8] != PNG_SIG || &head[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes([head[16], head[17], head[18], head[19]]);
    let height = u32::from_be_bytes([head[20], head[21], head[22], head[23]]);
    Some((width, height))
}

fn can_validate_inline(validated: &ValidatedOutputPath) -> bool {
    if validated.file_len > INLINE_VALIDATE_MAX_BYTES {
        return false;
    }
    let Some((w, h)) = peek_png_dimensions(&validated.full_path) else {
        return false;
    };
    w > 0 && h > 0 && w <= INLINE_VALIDATE_MAX_SIDE && h <= INLINE_VALIDATE_MAX_SIDE
}

fn check_canceled(cancel: Option<&AtomicBool>) -> Result<(), RpcError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(bad("generative_provider_failed", "validation canceled"));
    }
    Ok(())
}

fn set_step(step_atom: Option<&AtomicU8>, step: ValidationStep) {
    if let Some(atom) = step_atom {
        atom.store(step as u8, Ordering::Relaxed);
    }
}

fn decode_and_stage_file(
    validated: ValidatedOutputPath,
    provider: ProviderConfig,
    seed: u64,
    prompt_hash: String,
    cancel: Option<&AtomicBool>,
    step: Option<&AtomicU8>,
) -> Result<StagedAsset, RpcError> {
    let _span = tracing::info_span!("generative_asset_validate").entered();
    set_step(step, ValidationStep::ReadingFile);
    check_canceled(cancel)?;
    let bytes = regia_agent::req_path::read_file_capped(&validated.full_path, MAX_PNG_BYTES as u64).map_err(
        |_| {
            bad(
                "generative_bad_output",
                "provider PNG is missing or exceeds 16 MiB",
            )
        },
    )?;
    set_step(step, ValidationStep::DecodingPng);
    check_canceled(cancel)?;
    let mut decoder = png::Decoder::new(Cursor::new(&bytes));
    decoder.set_limits(png::Limits {
        bytes: 64 * 1024 * 1024,
    });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder
        .read_info()
        .map_err(|_| bad("generative_bad_output", "invalid PNG"))?;
    let info = reader.info();
    if info.width == 0
        || info.height == 0
        || info.width > MAX_PNG_SIDE
        || info.height > MAX_PNG_SIDE
        || info.animation_control.is_some()
    {
        return Err(bad(
            "generative_bad_output",
            "PNG must be static and at most 4096 pixels per side",
        ));
    }
    let buffer_size = reader
        .output_buffer_size()
        .filter(|size| *size <= 64 * 1024 * 1024)
        .ok_or_else(|| {
            bad(
                "generative_bad_output",
                "decoded PNG exceeds the allocation limit",
            )
        })?;
    let mut decoded = vec![0; buffer_size];
    let frame = reader
        .next_frame(&mut decoded)
        .map_err(|_| bad("generative_bad_output", "corrupt PNG"))?;
    reader
        .finish()
        .map_err(|_| bad("generative_bad_output", "truncated PNG"))?;
    let (width, height) = (frame.width, frame.height);
    let source = &decoded[..frame.buffer_size()];
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    match frame.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(source),
        png::ColorType::Rgb => {
            for pixel in source.as_chunks::<3>().0 {
                rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
            }
        }
        png::ColorType::Grayscale => {
            for &gray in source {
                rgba.extend_from_slice(&[gray, gray, gray, 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for pixel in source.as_chunks::<2>().0 {
                rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]]);
            }
        }
        png::ColorType::Indexed => {
            return Err(bad("generative_bad_output", "PNG palette was not expanded"));
        }
    }
    set_step(step, ValidationStep::BuildingPreview);
    check_canceled(cancel)?;
    let preview = build_preview(&rgba, width, height);

    set_step(step, ValidationStep::EncodingCanonical);
    check_canceled(cancel)?;
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|_| bad("generative_bad_output", "PNG encoding failed"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|_| bad("generative_bad_output", "PNG encoding failed"))?;
        writer
            .finish()
            .map_err(|_| bad("generative_bad_output", "PNG encoding failed"))?;
    }
    if png.len() > MAX_PNG_BYTES {
        return Err(bad("generative_bad_output", "canonical PNG exceeds 16 MiB"));
    }
    let digest = blake3::hash(&png).to_hex().to_string();
    set_step(step, ValidationStep::Complete);
    Ok(StagedAsset {
        png,
        digest,
        width,
        height,
        preview,
        provider,
        seed,
        prompt_hash,
        license: validated.license,
    })
}

fn finish_staging(
    world: &mut World,
    session: &mut GenerativeSession,
    provider: ProviderConfig,
    seed: u64,
    prompt_hash: String,
    outcome: Result<StagedAsset, RpcError>,
) {
    match outcome {
        Ok(staged) => {
            let notice = tr!(
                "ed-generative-asset-notice-staged",
                "Generated texture ready for review ({ $width } × { $height }).",
                width = staged.width,
                height = staged.height
            );
            crate::notifications::post(world, NotificationLevel::Info, NOTIFICATION_SOURCE, &notice);
            session.staged = Some(staged);
            session.error = None;
        }
        Err(error) => {
            let code = error_code_of(&error);
            let notice = tr!(
                "ed-generative-asset-notice-failed",
                "Generative asset request failed ({ $code }).",
                code = code.as_str()
            );
            crate::notifications::post(world, NotificationLevel::Error, NOTIFICATION_SOURCE, &notice);
            session.push_history(GenerativeHistoryEntry {
                seq: 0,
                outcome: HistoryOutcome::Failed,
                provider_tool: provider.tool,
                provider_method: provider.method,
                model: provider.model,
                seed,
                prompt_hash,
                license: None,
                width: None,
                height: None,
                digest: None,
                asset_path: None,
                asset_id: None,
                error_code: Some(code.clone()),
            });
            session.error = Some(code);
        }
    }
}

fn begin_validation(
    world: &mut World,
    session: &mut GenerativeSession,
    provider: ProviderConfig,
    seed: u64,
    prompt_hash: String,
    result: Result<Value, RpcError>,
) {
    let validated = session
        .root
        .as_deref()
        .ok_or_else(|| bad("generative_no_project", "open a project"))
        .and_then(|root| {
            result
                .map_err(|_| bad("generative_provider_failed", "provider request failed"))
                .and_then(|value| validate_output_path(root, value))
        });
    let validated = match validated {
        Ok(v) => v,
        Err(error) => {
            finish_staging(world, session, provider, seed, prompt_hash, Err(error));
            return;
        }
    };
    if can_validate_inline(&validated) {
        let outcome =
            decode_and_stage_file(validated, provider.clone(), seed, prompt_hash.clone(), None, None);
        finish_staging(world, session, provider, seed, prompt_hash, outcome);
        return;
    }
    let (tx, rx) = crossbeam_channel::bounded(1);
    let cancel = Arc::new(AtomicBool::new(false));
    let step = Arc::new(AtomicU8::new(ValidationStep::ReadingFile as u8));
    let worker_cancel = Arc::clone(&cancel);
    let worker_step = Arc::clone(&step);
    let worker_provider = provider.clone();
    let worker_prompt_hash = prompt_hash.clone();
    let spawn = std::thread::Builder::new()
        .name("regia-gen-validate".to_owned())
        .spawn(move || {
            let result = decode_and_stage_file(
                validated,
                worker_provider,
                seed,
                worker_prompt_hash,
                Some(&worker_cancel),
                Some(&worker_step),
            );
            if !worker_cancel.load(Ordering::Relaxed) {
                let _ = tx.send(result);
            }
        });
    if spawn.is_ok() {
        session.validating = Some(Validating {
            receiver: rx,
            cancel,
            step,
            provider,
            seed,
            prompt_hash,
        });
    } else {
        finish_staging(
            world,
            session,
            provider,
            seed,
            prompt_hash,
            Err(bad("generative_io", "could not start validation worker")),
        );
    }
}

/// Stores a quote reply. A `{path, license}` result clears any estimate and is not a failure.
/// A tool error or a bad `estimate` object is `generative_quote_failed`.
fn apply_quote(session: &mut GenerativeSession, result: Result<Value, RpcError>) -> Result<(), RpcError> {
    let rejected = || {
        bad(
            "generative_quote_failed",
            "The provider estimate is missing or not a decimal amount and a 3-letter currency",
        )
    };
    match result {
        Ok(value) => match crate::agent_usage::read_quote(&value) {
            crate::agent_usage::QuoteClass::Estimate(estimate) => {
                session.quote = Some(estimate);
                session.error = None;
                Ok(())
            }
            crate::agent_usage::QuoteClass::NoEstimate => {
                session.quote = None;
                session.error = None;
                Ok(())
            }
            crate::agent_usage::QuoteClass::Malformed => {
                session.error = Some("generative_quote_failed".to_string());
                Err(rejected())
            }
        },
        Err(_) => {
            session.error = Some("generative_quote_failed".to_string());
            Err(rejected())
        }
    }
}

/// A provider reply is either pixels, an exact pending job, or a refusal.
enum ClassifiedReply {
    Job(String),
    Output(Value),
    Failed(RpcError),
}

/// Job ids are a single token: letters, digits and `_` `.` `:` `-`, 1–128 bytes, no `..` and no slash.
fn valid_job_id(job: &str) -> bool {
    (1..=128).contains(&job.len())
        && !job.contains("..")
        && !job.contains('/')
        && !job.contains('\\')
        && job
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'))
}

/// `{"pending": "<job>"}` with no other field stays waiting. Any other `pending` object is refused
/// and is not staged. A result with no `pending` field is the path and license the validator reads.
fn classify_provider_value(result: Result<Value, RpcError>) -> ClassifiedReply {
    let value = match result {
        Ok(value) => value,
        Err(_) => {
            return ClassifiedReply::Failed(bad("generative_provider_failed", "provider request failed"));
        }
    };
    let Some(obj) = value.as_object() else {
        return ClassifiedReply::Output(value);
    };
    if !obj.contains_key("pending") {
        return ClassifiedReply::Output(value);
    }
    if obj.len() != 1 {
        return ClassifiedReply::Failed(bad(
            "generative_bad_output",
            "a pending reply contains only the pending field",
        ));
    }
    let Some(job) = obj.get("pending").and_then(Value::as_str) else {
        return ClassifiedReply::Failed(bad("generative_bad_output", "pending must be a job id"));
    };
    if !valid_job_id(job) {
        return ClassifiedReply::Failed(bad(
            "generative_bad_output",
            "pending job id must be 1–128 bytes of letters, digits, '_', '.', ':' or '-', with no '..'",
        ));
    }
    ClassifiedReply::Job(job.to_owned())
}

fn accept_provider_reply(
    world: &mut World,
    session: &mut GenerativeSession,
    provider: ProviderConfig,
    seed: u64,
    prompt_hash: String,
    result: Result<Value, RpcError>,
) {
    match classify_provider_value(result) {
        ClassifiedReply::Job(id) => {
            session.provider_job = Some(ProviderJob {
                id,
                provider,
                seed,
                prompt_hash,
            });
            session.skip_job_poll = true;
            session.error = None;
        }
        ClassifiedReply::Output(value) => {
            session.provider_job = None;
            session.skip_job_poll = false;
            begin_validation(world, session, provider, seed, prompt_hash, Ok(value));
        }
        ClassifiedReply::Failed(error) => {
            session.provider_job = None;
            session.skip_job_poll = false;
            finish_staging(world, session, provider, seed, prompt_hash, Err(error));
        }
    }
}

/// Asks the same tool and method for the recorded job. The prompt is not sent again.
fn poll_provider_job(world: &mut World, session: &mut GenerativeSession) {
    if session.skip_job_poll || session.pending.is_some() || session.validating.is_some() {
        return;
    }
    let Some(job) = session.provider_job.clone() else {
        return;
    };
    match regia_agent::call_local(
        world,
        "editor.tool_call",
        json!({
            "tool": job.provider.tool,
            "method": job.provider.method,
            "params": { "job": job.id },
            "timeout_ms": PROVIDER_CALL_TIMEOUT_MS,
        }),
        Some("editor:generative"),
    ) {
        LocalReply::Done(result) => {
            accept_provider_reply(world, session, job.provider, job.seed, job.prompt_hash, result)
        }
        LocalReply::Pending(receiver) => {
            session.pending = Some(Pending {
                receiver,
                provider: job.provider,
                seed: job.seed,
                prompt_hash: job.prompt_hash,
                quote: false,
            });
        }
    }
}

fn poll(world: &mut World, session: &mut GenerativeSession) {
    // A job recorded on an earlier call is eligible. One recorded below sets the flag again.
    session.skip_job_poll = false;
    if let Some(pending) = session.pending.take() {
        match pending.receiver.try_recv() {
            Ok(response) => {
                let result = response.result.ok_or_else(|| {
                    response
                        .error
                        .unwrap_or_else(|| bad("generative_provider_failed", "provider returned no result"))
                });
                if pending.quote {
                    // The status call already returned. The error string is what the next status reads.
                    let _ = apply_quote(session, result);
                } else {
                    accept_provider_reply(
                        world,
                        session,
                        pending.provider,
                        pending.seed,
                        pending.prompt_hash,
                        result,
                    );
                }
            }
            Err(crossbeam_channel::TryRecvError::Empty) => session.pending = Some(pending),
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                if pending.quote {
                    session.error = Some("generative_quote_failed".to_string());
                } else {
                    session.provider_job = None;
                    session.skip_job_poll = false;
                    finish_staging(
                        world,
                        session,
                        pending.provider,
                        pending.seed,
                        pending.prompt_hash,
                        Err(bad("generative_provider_failed", "provider disconnected")),
                    );
                }
            }
        }
    }
    if let Some(validating) = session.validating.take() {
        match validating.receiver.try_recv() {
            Ok(result) => finish_staging(
                world,
                session,
                validating.provider,
                validating.seed,
                validating.prompt_hash,
                result,
            ),
            Err(crossbeam_channel::TryRecvError::Empty) => session.validating = Some(validating),
            Err(crossbeam_channel::TryRecvError::Disconnected) => finish_staging(
                world,
                session,
                validating.provider,
                validating.seed,
                validating.prompt_hash,
                Err(bad(
                    "generative_provider_failed",
                    "validation worker stopped unexpectedly",
                )),
            ),
        }
    }
    if !session.skip_job_poll {
        poll_provider_job(world, session);
    }
}

/// Polls a configured provider and background validation worker without blocking.
/// Project changes discard session-local state.
pub fn tick(world: &mut World) {
    let _span = tracing::trace_span!("generative_asset_poll").entered();
    let Some(mut session) = world.remove_resource::<GenerativeSession>() else {
        return;
    };
    sync_project(world, &mut session);
    poll(world, &mut session);
    world.insert_resource(session);
}

/// Lists valid discovered external editor tools that declare callable methods.
/// Never launches processes or performs network I/O.
#[must_use]
pub fn discovered_providers(world: &mut World) -> Vec<DiscoveredProviderTool> {
    let project = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone());
    let mut host = world.get_resource_or_insert_with(ToolHost::default);
    host.ensure_discovered(project.as_deref());
    let mut tools = Vec::new();
    for tool in host.discovered() {
        let Ok(manifest) = &tool.manifest else {
            continue;
        };
        if manifest.provides.is_empty() {
            continue;
        }
        let id = manifest.id.clone();
        let running = matches!(host.status(&id), ToolStatus::Running);
        let methods = manifest
            .provides
            .iter()
            .map(|m| DiscoveredProviderMethod {
                name: m.name.clone(),
                description: m.description.clone(),
                permission: m.permission.clone(),
            })
            .collect();
        tools.push(DiscoveredProviderTool {
            id,
            title: manifest.title().to_owned(),
            running,
            methods,
        });
    }
    tools.sort_by(|a, b| a.id.cmp(&b.id));
    tools
}

/// Opens the Generative assets window (view state; never recorded on `UndoStack`).
pub fn open_window(world: &mut World) {
    world
        .get_resource_or_insert_with(GenerativeWindowState::default)
        .open = true;
}

/// Closes the Generative assets window (view state; never recorded on `UndoStack`).
pub fn close_window(world: &mut World) {
    world
        .get_resource_or_insert_with(GenerativeWindowState::default)
        .open = false;
}

/// Returns whether the Generative assets window is currently open.
#[must_use]
pub fn is_window_open(world: &World) -> bool {
    world
        .get_resource::<GenerativeWindowState>()
        .is_some_and(|w| w.open)
}

/// Atomic file publication helper shared by initial acceptance and undo-stack redo.
fn write_generated_folder(
    root: &Path,
    name: &str,
    dir_rel: &str,
    png: &[u8],
    meta_ron: &[u8],
    allow_existing_empty_dir: bool,
) -> Result<(), RpcError> {
    let destination = regia_core::project_path::resolve_write(root, dir_rel)
        .map_err(|_| bad("generative_bad_path", "destination is outside the project"))?;
    no_links(root, Path::new(dir_rel))?;

    let png_name = format!("{name}.png");
    let meta_name = format!("{name}.png.meta");

    if let Ok(meta) = destination.symlink_metadata() {
        if !allow_existing_empty_dir || !meta.is_dir() || meta.file_type().is_symlink() {
            return Err(bad("generative_exists", "destination already exists"));
        }
        let png_dest = destination.join(&png_name);
        let meta_dest = destination.join(&meta_name);
        if png_dest.symlink_metadata().is_ok() || meta_dest.symlink_metadata().is_ok() {
            return Err(bad("generative_exists", "destination already exists"));
        }
        let token = regia_agent::endpoint::new_token();
        let png_tmp = destination.join(format!(".{png_name}.{token}.tmp"));
        let meta_tmp = destination.join(format!(".{meta_name}.{token}.tmp"));
        let write_in_place = || -> Result<(), std::io::Error> {
            regia_agent::confined_fs::write(&png_tmp, png)?;
            regia_agent::confined_fs::write(&meta_tmp, meta_ron)?;
            regia_agent::confined_fs::rename(&png_tmp, &png_dest)?;
            regia_agent::confined_fs::rename(&meta_tmp, &meta_dest)?;
            Ok(())
        };
        let res = write_in_place();
        if res.is_err() {
            let _ = std::fs::remove_file(&png_tmp);
            let _ = std::fs::remove_file(&meta_tmp);
        }
        return res.map_err(|_| {
            bad(
                "generative_io",
                "could not publish new asset; existing assets retained",
            )
        });
    }

    let staging_rel = format!(".regia/generative/publish_{}", regia_agent::endpoint::new_token());
    let staging = regia_core::project_path::resolve_write(root, &staging_rel)
        .map_err(|_| bad("generative_bad_path", "staging is outside the project"))?;
    no_links(root, Path::new(&staging_rel))?;
    let publish = || -> Result<(), std::io::Error> {
        std::fs::create_dir_all(
            staging
                .parent()
                .ok_or_else(|| std::io::Error::other("missing staging parent"))?,
        )?;
        std::fs::create_dir(&staging)?;
        regia_agent::confined_fs::write(staging.join(&png_name), png)?;
        regia_agent::confined_fs::write(staging.join(&meta_name), meta_ron)?;
        std::fs::create_dir_all(
            destination
                .parent()
                .ok_or_else(|| std::io::Error::other("missing destination parent"))?,
        )?;
        if destination.symlink_metadata().is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "destination exists",
            ));
        }
        regia_agent::confined_fs::rename(&staging, &destination)
    };
    let result = publish();
    if staging.is_dir() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    result.map_err(|_| {
        bad(
            "generative_io",
            "could not publish new asset; existing assets retained",
        )
    })
}

/// Global undo-stack command representing one accepted generated texture publication.
struct PublishGeneratedAsset {
    root: PathBuf,
    name: String,
    dir_rel: String,
    asset_rel: String,
    png: Vec<u8>,
    meta_ron: Vec<u8>,
    applied: bool,
}

/// Returns whether the currently open project canonicalizes to `expected_root`.
fn active_project_matches(world: &World, expected_root: &Path) -> bool {
    world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.as_deref())
        .and_then(|path| path.canonicalize().ok())
        .is_some_and(|current| current == expected_root)
}

impl EditorCommand for PublishGeneratedAsset {
    fn apply(&mut self, world: &mut World) {
        if self.applied {
            return;
        }
        if !active_project_matches(world, &self.root) {
            tracing::warn!(
                target: "regia_editor",
                "redo generative asset {}: active project changed",
                self.asset_rel
            );
            return;
        }
        match write_generated_folder(
            &self.root,
            &self.name,
            &self.dir_rel,
            &self.png,
            &self.meta_ron,
            true,
        ) {
            Ok(()) => {
                self.applied = true;
                crate::content_index::invalidate(world);
                crate::extension::events::assets_imported(world, &[&self.asset_rel]);
                let notice = tr!(
                    "ed-generative-asset-notice-redone",
                    "Restored generated texture { $path } (redo).",
                    path = self.asset_rel.as_str()
                );
                crate::notifications::post(world, NotificationLevel::Info, NOTIFICATION_SOURCE, &notice);
            }
            Err(err) => {
                tracing::warn!(
                    target: "regia_editor",
                    "redo generative asset {}: {}",
                    self.asset_rel,
                    err.message
                );
                let notice = tr!(
                    "ed-generative-asset-notice-redo-blocked",
                    "Could not restore generated texture { $path }: destination already exists.",
                    path = self.asset_rel.as_str()
                );
                crate::notifications::post(world, NotificationLevel::Warning, NOTIFICATION_SOURCE, &notice);
            }
        }
    }

    fn revert(&mut self, world: &mut World) {
        if !self.applied {
            return;
        }
        if !active_project_matches(world, &self.root) {
            tracing::warn!(
                target: "regia_editor",
                "undo generative asset {}: active project changed",
                self.asset_rel
            );
            return;
        }
        if no_links(&self.root, Path::new(&self.dir_rel)).is_err() {
            tracing::warn!(
                target: "regia_editor",
                "undo generative asset {}: refused symlinked path",
                self.asset_rel
            );
            return;
        }
        let Ok(dir) = regia_core::project_path::resolve_write(&self.root, &self.dir_rel) else {
            return;
        };
        if let Err(e) = crate::atomic_write::guard_remove(&dir.join(format!("{}.png", self.name))) {
            tracing::warn!(target: "regia_editor", "undo generative asset {}: {e}", self.asset_rel);
            return;
        }
        let mut removed_all = true;
        for file_name in [format!("{}.png", self.name), format!("{}.png.meta", self.name)] {
            let path = dir.join(file_name);
            if let Ok(meta) = path.symlink_metadata() {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    tracing::warn!(
                        target: "regia_editor",
                        "undo generative asset {}: refused non-regular file {}",
                        self.asset_rel,
                        path.display()
                    );
                    removed_all = false;
                } else if let Err(e) = crate::atomic_write::remove_file(&path) {
                    tracing::warn!(
                        target: "regia_editor",
                        "undo generative asset {}: {e}",
                        path.display()
                    );
                    removed_all = false;
                }
            }
        }
        if !removed_all {
            crate::content_index::invalidate(world);
            return;
        }
        // Only removes the directory when completely empty, preserving any foreign user files.
        let _ = std::fs::remove_dir(&dir);
        self.applied = false;
        crate::content_index::invalidate(world);
        crate::extension::events::asset_deleted(world, &self.asset_rel);
        let notice = tr!(
            "ed-generative-asset-notice-undone",
            "Removed generated texture { $path } (undo).",
            path = self.asset_rel.as_str()
        );
        crate::notifications::post(world, NotificationLevel::Info, NOTIFICATION_SOURCE, &notice);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn touched(&self) -> Vec<CommandTouch> {
        vec![CommandTouch::asset(&self.asset_rel, None)]
    }

    fn description(&self) -> String {
        format!("Accept generated texture {}", self.name)
    }

    fn activity_targets(&self) -> (Vec<u64>, Vec<String>) {
        (Vec::new(), vec![self.asset_rel.clone()])
    }
}

fn accept_files(
    root: &Path,
    staged: &StagedAsset,
    name: &str,
) -> Result<(Value, PublishGeneratedAsset, String), RpcError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(bad(
            "generative_bad_params",
            "name must contain 1–64 ASCII letters, digits, _ or -",
        ));
    }
    let dir_rel = format!("assets/generated/{name}");
    let asset_rel = format!("{dir_rel}/{name}.png");
    let mut meta = regia_asset::MetaSidecar::new("png", regia_asset::AssetId::new_random());
    meta.provenance = Some(regia_asset::Provenance {
        tool: regia_asset::ProvenanceTool::Generator,
        generator: Some("model-provider".into()),
        seed: Some(staged.seed),
        model: Some(staged.provider.model.clone()),
        extensions: [
            ("provider_tool".into(), staged.provider.tool.clone()),
            ("provider_method".into(), staged.provider.method.clone()),
            ("license".into(), staged.license.clone()),
            ("prompt_blake3".into(), staged.prompt_hash.clone()),
        ]
        .into(),
        ..regia_asset::Provenance::default()
    });
    let text = meta
        .to_ron_string()
        .map_err(|_| bad("generative_io", "could not serialize provenance"))?;
    let meta_bytes = text.into_bytes();
    write_generated_folder(root, name, &dir_rel, &staged.png, &meta_bytes, false)?;
    let asset_id = meta.id.to_string();
    let command = PublishGeneratedAsset {
        root: root.to_path_buf(),
        name: name.to_owned(),
        dir_rel,
        asset_rel: asset_rel.clone(),
        png: staged.png.clone(),
        meta_ron: meta_bytes,
        applied: true,
    };
    let reply = json!({
        "state": "accepted",
        "path": asset_rel,
        "asset_id": asset_id,
        "reviewer": "pending",
    });
    Ok((reply, command, asset_id))
}

fn handle(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let args: Params = serde_json::from_value(params.clone())
        .map_err(|_| bad("generative_bad_params", "unknown field or invalid parameter type"))?;
    let mut session = world.remove_resource::<GenerativeSession>().unwrap_or_default();
    sync_project(world, &mut session);
    let action = args.action.as_deref().unwrap_or("status");
    if action != "discard" {
        poll(world, &mut session);
    }
    let result = (|| match action {
        "status" => Ok(status_json(&session, is_window_open(world))),
        "open" => {
            open_window(world);
            Ok(status_json(&session, true))
        }
        "close" => {
            close_window(world);
            Ok(status_json(&session, false))
        }
        "history" => {
            let entries: Vec<Value> = session
                .history
                .iter()
                .map(GenerativeHistoryEntry::to_json)
                .collect();
            Ok(json!({
                "entries": entries,
                "count": session.history.len(),
                "capacity": MAX_HISTORY_ENTRIES,
            }))
        }
        "providers" => {
            let providers: Vec<Value> = discovered_providers(world)
                .into_iter()
                .map(|tool| {
                    let methods: Vec<Value> = tool
                        .methods
                        .into_iter()
                        .map(|m| {
                            json!({
                                "name": m.name,
                                "description": m.description,
                                "permission": m.permission,
                            })
                        })
                        .collect();
                    json!({
                        "id": tool.id,
                        "title": tool.title,
                        "running": tool.running,
                        "methods": methods,
                    })
                })
                .collect();
            Ok(json!({ "providers": providers }))
        }
        "reveal" => {
            let seq = args
                .seq
                .ok_or_else(|| bad("generative_bad_params", "reveal needs seq"))?;
            let path = session
                .history
                .iter()
                .find(|entry| entry.seq == seq && entry.outcome == HistoryOutcome::Accepted)
                .and_then(|entry| entry.asset_path.clone())
                .ok_or_else(|| {
                    bad(
                        "generative_not_found",
                        "no accepted history entry has that seq in this session",
                    )
                })?;
            world
                .get_resource_or_insert_with(crate::asset_panels::AssetPanels::default)
                .select(path.clone());
            Ok(json!({ "revealed": path, "seq": seq }))
        }
        "discard" => {
            session.skip_job_poll = false;
            if let Some(job) = session.provider_job.take() {
                // The in-flight poll is the same request. Drop it so the history has one row.
                session.pending = None;
                session.push_history(GenerativeHistoryEntry {
                    seq: 0,
                    outcome: HistoryOutcome::Discarded,
                    provider_tool: job.provider.tool,
                    provider_method: job.provider.method,
                    model: job.provider.model,
                    seed: job.seed,
                    prompt_hash: job.prompt_hash,
                    license: None,
                    width: None,
                    height: None,
                    digest: None,
                    asset_path: None,
                    asset_id: None,
                    error_code: None,
                });
            } else if let Some(pending) = session.pending.take() {
                // A quote never staged a texture, so it has no generation history row.
                if !pending.quote {
                    session.push_history(GenerativeHistoryEntry {
                        seq: 0,
                        outcome: HistoryOutcome::Discarded,
                        provider_tool: pending.provider.tool,
                        provider_method: pending.provider.method,
                        model: pending.provider.model,
                        seed: pending.seed,
                        prompt_hash: pending.prompt_hash,
                        license: None,
                        width: None,
                        height: None,
                        digest: None,
                        asset_path: None,
                        asset_id: None,
                        error_code: None,
                    });
                }
            }
            if let Some(validating) = session.cancel_validating() {
                session.push_history(GenerativeHistoryEntry {
                    seq: 0,
                    outcome: HistoryOutcome::Discarded,
                    provider_tool: validating.provider.tool,
                    provider_method: validating.provider.method,
                    model: validating.provider.model,
                    seed: validating.seed,
                    prompt_hash: validating.prompt_hash,
                    license: None,
                    width: None,
                    height: None,
                    digest: None,
                    asset_path: None,
                    asset_id: None,
                    error_code: None,
                });
            }
            if let Some(staged) = session.staged.take() {
                session.push_history(GenerativeHistoryEntry {
                    seq: 0,
                    outcome: HistoryOutcome::Discarded,
                    provider_tool: staged.provider.tool,
                    provider_method: staged.provider.method,
                    model: staged.provider.model,
                    seed: staged.seed,
                    prompt_hash: staged.prompt_hash,
                    license: Some(staged.license),
                    width: Some(staged.width),
                    height: Some(staged.height),
                    digest: Some(staged.digest),
                    asset_path: None,
                    asset_id: None,
                    error_code: None,
                });
            }
            session.error = None;
            session.quote = None;
            Ok(status_json(&session, is_window_open(world)))
        }
        "configure" => {
            if session.is_busy() {
                return Err(bad(
                    "generative_busy",
                    "discard or accept the current request first",
                ));
            }
            session.provider = if args.clear {
                None
            } else {
                Some(ProviderConfig {
                    tool: short(args.tool)?,
                    method: short(args.method)?,
                    model: short(args.model)?,
                })
            };
            session.error = None;
            Ok(status_json(&session, is_window_open(world)))
        }
        "start" => {
            let provider = session.provider.clone().ok_or_else(|| {
                bad(
                    "generative_no_provider",
                    "configure an external model provider first",
                )
            })?;
            if session.is_busy() {
                return Err(bad(
                    "generative_busy",
                    "discard or accept the current request first",
                ));
            }
            if session.root.is_none() {
                return Err(bad("generative_no_project", "open a project"));
            }
            let prompt = args
                .prompt
                .filter(|p| !p.trim().is_empty() && p.len() <= 4096)
                .ok_or_else(|| bad("generative_bad_params", "prompt must contain 1–4096 bytes"))?;
            let hash = blake3::hash(prompt.as_bytes()).to_hex().to_string();
            session.error = None;
            match regia_agent::call_local(
                world,
                "editor.tool_call",
                json!({
                    "tool": provider.tool,
                    "method": provider.method,
                    "params": {
                        "prompt": prompt,
                        "model": provider.model,
                        "seed": args.seed,
                    },
                    "timeout_ms": PROVIDER_CALL_TIMEOUT_MS,
                }),
                Some("editor:generative"),
            ) {
                LocalReply::Done(result) => {
                    accept_provider_reply(world, &mut session, provider, args.seed, hash, result);
                }
                LocalReply::Pending(receiver) => {
                    session.pending = Some(Pending {
                        receiver,
                        provider,
                        seed: args.seed,
                        prompt_hash: hash,
                        quote: false,
                    });
                }
            }
            Ok(status_json(&session, is_window_open(world)))
        }
        "quote" => {
            let provider = session.provider.clone().ok_or_else(|| {
                bad(
                    "generative_no_provider",
                    "configure an external model provider first",
                )
            })?;
            if session.is_busy() {
                return Err(bad(
                    "generative_busy",
                    "discard or accept the current request first",
                ));
            }
            if session.root.is_none() {
                return Err(bad("generative_no_project", "open a project"));
            }
            let prompt = args
                .prompt
                .filter(|p| !p.trim().is_empty() && p.len() <= 4096)
                .ok_or_else(|| bad("generative_bad_params", "prompt must contain 1–4096 bytes"))?;
            let hash = blake3::hash(prompt.as_bytes()).to_hex().to_string();
            // A new quote clears the last error. It does not start generation and does not
            // drop a previous estimate until the provider answers.
            session.error = None;
            match regia_agent::call_local(
                world,
                "editor.tool_call",
                json!({
                    "tool": provider.tool,
                    "method": provider.method,
                    "params": {
                        "quote": true,
                        "prompt": prompt,
                        "model": provider.model,
                        "seed": args.seed,
                    },
                    "timeout_ms": 30_000,
                }),
                Some("editor:generative"),
            ) {
                LocalReply::Done(result) => apply_quote(&mut session, result)?,
                LocalReply::Pending(receiver) => {
                    session.pending = Some(Pending {
                        receiver,
                        provider,
                        seed: args.seed,
                        prompt_hash: hash,
                        quote: true,
                    });
                }
            }
            Ok(status_json(&session, is_window_open(world)))
        }
        "accept" => {
            if !args.confirm {
                return Err(bad(
                    "generative_confirmation_required",
                    "review the staged result and set confirm:true",
                ));
            }
            let permissions = world
                .get_resource::<regia_agent::AgentPermissions>()
                .cloned()
                .unwrap_or_default();
            if !permissions.allows(Permission::Assets) {
                return Err(permissions.denied_error(Permission::Assets));
            }
            let staged = session
                .staged
                .as_ref()
                .ok_or_else(|| bad("generative_not_staged", "wait for a staged result"))?;
            let root = session
                .root
                .as_deref()
                .ok_or_else(|| bad("generative_no_project", "open a project"))?;
            let name = args
                .name
                .as_deref()
                .ok_or_else(|| bad("generative_bad_params", "name is required"))?;
            let (reply, command, asset_id) = accept_files(root, staged, name)?;
            let asset_rel = command.asset_rel.clone();
            let accepted = session.staged.take();
            {
                let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
                stack.seal();
                stack.push(Box::new(command));
                stack.seal();
            }
            crate::content_index::invalidate(world);
            crate::extension::events::assets_imported(world, &[&asset_rel]);
            let notice = tr!(
                "ed-generative-asset-notice-accepted",
                "Published generated texture { $path }.",
                path = asset_rel.as_str()
            );
            crate::notifications::post(world, NotificationLevel::Info, NOTIFICATION_SOURCE, &notice);
            if let Some(staged) = accepted {
                session.push_history(GenerativeHistoryEntry {
                    seq: 0,
                    outcome: HistoryOutcome::Accepted,
                    provider_tool: staged.provider.tool,
                    provider_method: staged.provider.method,
                    model: staged.provider.model,
                    seed: staged.seed,
                    prompt_hash: staged.prompt_hash,
                    license: Some(staged.license),
                    width: Some(staged.width),
                    height: Some(staged.height),
                    digest: Some(staged.digest),
                    asset_path: Some(asset_rel),
                    asset_id: Some(asset_id),
                    error_code: None,
                });
            }
            Ok(reply)
        }
        _ => Err(bad("generative_bad_params", "unknown workflow action")),
    })();
    world.insert_resource(session);
    result
}

/// Agent control of the same provider workflow the editor window exposes.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.generative_asset",
            tool: "generative_asset",
            description: "Configure a user model-provider tool, ask it for a cost estimate, generate a PNG into review staging, inspect, discard or explicitly accept a new source asset (undoable on the global undo stack), or inspect session history and discovered provider tools. No bundled model or credentials. quote does not start generation.",
            params: &[
                ParamSchema {
                    name: "action",
                    kind: "string",
                    required: false,
                    description: "status, configure, quote, start, discard, accept, history, providers, reveal, open or close.",
                },
                ParamSchema {
                    name: "tool",
                    kind: "string",
                    required: false,
                    description: "Configured external editor tool id.",
                },
                ParamSchema {
                    name: "method",
                    kind: "string",
                    required: false,
                    description: "Provider's declared method.",
                },
                ParamSchema {
                    name: "model",
                    kind: "string",
                    required: false,
                    description: "Provider model identifier; never credentials.",
                },
                ParamSchema {
                    name: "clear",
                    kind: "boolean",
                    required: false,
                    description: "Remove provider configuration.",
                },
                ParamSchema {
                    name: "prompt",
                    kind: "string",
                    required: false,
                    description: "Generation prompt, at most 4096 bytes; not persisted.",
                },
                ParamSchema {
                    name: "seed",
                    kind: "integer",
                    required: false,
                    description: "Provider seed, default 0.",
                },
                ParamSchema {
                    name: "name",
                    kind: "string",
                    required: false,
                    description: "New asset folder/name on accept.",
                },
                ParamSchema {
                    name: "confirm",
                    kind: "boolean",
                    required: false,
                    description: "Explicit approval after reviewing the staged result.",
                },
                ParamSchema {
                    name: "seq",
                    kind: "integer",
                    required: false,
                    description: "History entry for reveal; it must be an accepted entry.",
                },
            ],
            result: "{ state?, phase?, progress?, window_open?, history_count?, configured?, provider?, asset?, error?, path?, asset_id?, reviewer?, entries?, count?, capacity?, providers?, revealed?, seq?, estimate? }. estimate is {amount, currency, note?, text} from quote.",
            mutating: true,
            permission: Permission::Tools,
        },
        handle as Handler,
    )]
}

/// Tools ▸ Generative assets… menu entry. Opens the Generative assets window.
pub fn menu_item(ui: &mut egui::Ui, world: &mut World) -> Option<String> {
    if crate::agent_parity::action_menu_item(ui, &crate::agent_parity::TOOLS_GENERATIVE_ASSETS).clicked() {
        open_window(world);
        ui.close();
    }
    None
}

/// Adds the keyboard-accessible workflow entry to the Tools panel.
pub fn entry(ui: &mut egui::Ui, world: &mut World) {
    if crate::agent_parity::action_button(ui, &crate::agent_parity::TOOLS_GENERATIVE_ASSETS).clicked() {
        open_window(world);
    }
}

fn localized_phase(phase: GenerativePhase) -> String {
    match phase {
        GenerativePhase::Idle => tr!("ed-generative-asset-phase-idle", "Idle"),
        GenerativePhase::WaitingProvider => {
            tr!("ed-generative-asset-phase-provider", "Waiting for provider")
        }
        GenerativePhase::Validating => {
            tr!("ed-generative-asset-phase-validating", "Validating PNG")
        }
        GenerativePhase::Staged => tr!("ed-generative-asset-phase-staged", "Staged for review"),
        GenerativePhase::Failed => tr!("ed-generative-asset-phase-failed", "Failed"),
    }
}

/// Localized recovery line for a workflow error code: what went wrong and what to do next.
/// Codes a provider tool reports itself are not known here and read as a provider failure.
#[must_use]
pub fn error_recovery_text(code: &str) -> String {
    match code {
        "generative_bad_params" => tr!(
            "ed-generative-asset-recover-bad-params",
            "Check the fields: tool, method and model need 1–128 printable bytes, the prompt 1–4096 bytes, and the name a portable folder name."
        ),
        "generative_busy" => tr!(
            "ed-generative-asset-recover-busy",
            "A request or staged result is still active. Accept or discard it first."
        ),
        "generative_no_provider" => tr!(
            "ed-generative-asset-recover-no-provider",
            "Choose a provider tool and method, then press Configure."
        ),
        "generative_no_project" => tr!(
            "ed-generative-asset-recover-no-project",
            "Open a project first; generated assets are written into it."
        ),
        "generative_confirmation_required" => tr!(
            "ed-generative-asset-recover-confirm",
            "Review the image and its rights, then accept it."
        ),
        "generative_not_staged" => tr!(
            "ed-generative-asset-recover-not-staged",
            "There is no staged result. Generate a texture first."
        ),
        "generative_bad_path" => tr!(
            "ed-generative-asset-recover-bad-path",
            "The provider wrote outside .regia/generative/ or used a link. Fix the provider tool, then try again."
        ),
        "generative_bad_output" => tr!(
            "ed-generative-asset-recover-bad-output",
            "The provider output is not a static PNG within the size limits. Try again, or check the provider tool."
        ),
        "generative_exists" => tr!(
            "ed-generative-asset-recover-exists",
            "An asset folder with that name already exists. Choose another name."
        ),
        "generative_io" => tr!(
            "ed-generative-asset-recover-io",
            "The project files could not be read or written. Check free space and permissions, then try again."
        ),
        "generative_not_found" => tr!(
            "ed-generative-asset-recover-not-found",
            "That history entry is gone or was not accepted."
        ),
        "generative_quote_failed" => tr!(
            "ed-generative-asset-recover-quote",
            "The provider did not return a decimal amount and a 3-letter currency. Generation was not started."
        ),
        _ => tr!(
            "ed-generative-asset-recover-provider",
            "The provider tool reported an error or did not answer in time. Check the tool in the Tools panel, then try again."
        ),
    }
}

fn provider_item_text(tool: &DiscoveredProviderTool, method: &DiscoveredProviderMethod) -> String {
    let state = if tool.running {
        tr!("ed-generative-asset-tool-running", "running")
    } else {
        tr!("ed-generative-asset-tool-stopped", "stopped")
    };
    tr!(
        "ed-generative-asset-provider-item",
        "{ $title } — { $method } ({ $state })",
        title = tool.title.as_str(),
        method = method.name.as_str(),
        state = state
    )
}

fn outcome_badge(outcome: HistoryOutcome, tokens: &crate::theme::ThemeTokens) -> (String, egui::Color32) {
    match outcome {
        HistoryOutcome::Accepted => (
            tr!("ed-generative-asset-outcome-accepted", "Accepted"),
            tokens.strong,
        ),
        HistoryOutcome::Discarded => (
            tr!("ed-generative-asset-outcome-discarded", "Discarded"),
            tokens.muted,
        ),
        HistoryOutcome::Failed => (tr!("ed-generative-asset-outcome-failed", "Failed"), tokens.error),
    }
}

/// Draws one history row: outcome badge, sequence and model on the first line; reveal (accepted
/// rows) and image facts on the second. Both lines are one control high so rows stay uniform for
/// `show_rows`.
fn history_row(
    ui: &mut egui::Ui,
    entry: &GenerativeHistoryEntry,
    tokens: &crate::theme::ThemeTokens,
    line_height: f32,
) -> Option<Value> {
    let mut action = None;
    ui.horizontal(|ui| {
        ui.set_min_height(line_height);
        let (badge, color) = outcome_badge(entry.outcome, tokens);
        ui.colored_label(color, badge);
        ui.add(
            egui::Label::new(tr!(
                "ed-generative-asset-history-row",
                "#{ $seq } · { $model }",
                seq = entry.seq,
                model = entry.model.as_str()
            ))
            .truncate(),
        );
    });
    ui.horizontal(|ui| {
        ui.set_min_height(line_height);
        if entry.outcome == HistoryOutcome::Accepted
            && entry.asset_path.is_some()
            && crate::agent_parity::action_button(ui, &crate::agent_parity::GENERATIVE_REVEAL).clicked()
        {
            action = Some(json!({"action": "reveal", "seq": entry.seq}));
        }
        let facts = match (entry.width, entry.height, entry.error_code.as_deref()) {
            (_, _, Some(code)) => tr!(
                "ed-generative-asset-history-failed",
                "seed { $seed }; { $code }",
                seed = entry.seed,
                code = code
            ),
            (Some(width), Some(height), None) => tr!(
                "ed-generative-asset-history-image",
                "seed { $seed }; { $width } × { $height }",
                seed = entry.seed,
                width = width,
                height = height
            ),
            _ => tr!(
                "ed-generative-asset-history-seed",
                "seed { $seed }",
                seed = entry.seed
            ),
        };
        ui.add(egui::Label::new(facts).truncate());
    });
    action
}

/// Draws the provider picker, request fields, the staged review (metadata, digest, preview,
/// review confirmation, accept and discard), localized error recovery and the session history.
pub fn show_window(ctx: &egui::Context, world: &mut World) {
    let _span = tracing::trace_span!("generative_asset_window").entered();
    let Some(mut form) = world.remove_resource::<GenerativeWindowState>() else {
        return;
    };
    if !form.open {
        world.insert_resource(form);
        return;
    }
    // egui may run the UI closure more than once in a single frame (sizing/discard passes).
    // Guard polling, discovery and dispatched actions by cumulative frame number so side effects
    // run once.
    let frame = ctx.cumulative_frame_nr();
    if form.last_tick_frame != Some(frame) {
        form.last_tick_frame = Some(frame);
        tick(world);
        let current_project = world
            .get_resource::<GenerativeSession>()
            .and_then(GenerativeSession::project_root)
            .map(Path::to_path_buf);
        if form.last_project.is_some() && form.last_project != current_project {
            form.message.clear();
            form.last_error_code = None;
        }
        form.last_project = current_project;
        let _span = tracing::trace_span!("generative_asset_discovery").entered();
        form.providers = discovered_providers(world);
    }
    let tokens = crate::theme::ui_tokens(ctx);
    let session_ref = &*world;
    let session = session_ref.get_resource::<GenerativeSession>();
    let phase = session.map_or(GenerativePhase::Idle, GenerativeSession::phase);
    let progress = session.and_then(GenerativeSession::validation_progress);
    let configured = session.is_some_and(|s| s.provider().is_some());
    let staged = session.and_then(GenerativeSession::staged);
    let session_error = session.and_then(GenerativeSession::error_code);
    let estimate_view = session.and_then(|s| {
        s.quote.as_ref().map(|quote| {
            (
                quote.amount.canonical(),
                quote.currency.clone(),
                quote.note.clone(),
            )
        })
    });
    let staged_digest = staged.map(|s| s.digest.as_str());
    if form.reviewed_digest.as_deref() != staged_digest {
        // A new staged image needs its own review.
        form.reviewed = false;
        form.reviewed_digest = staged_digest.map(str::to_owned);
    }
    if let Some(staged) = staged {
        let expected_bytes = (staged.preview.width as usize)
            .checked_mul(staged.preview.height as usize)
            .and_then(|n| n.checked_mul(4));
        if form.preview.as_ref().is_none_or(|(old, _)| old != &staged.digest)
            && !staged.preview.rgba.is_empty()
            && expected_bytes == Some(staged.preview.rgba.len())
        {
            let size = [staged.preview.width as usize, staged.preview.height as usize];
            form.preview = Some((
                staged.digest.clone(),
                ctx.load_texture(
                    "generative_asset_preview",
                    egui::ColorImage::from_rgba_unmultiplied(size, &staged.preview.rgba),
                    egui::TextureOptions::LINEAR,
                ),
            ));
        }
    } else {
        form.preview = None;
    }
    let mut open = form.open;
    let mut action = None;
    let mut copy = None;
    let mut picked: Option<(String, String)> = None;
    let mut open_tools: Option<String> = None;
    let is_busy = matches!(
        phase,
        GenerativePhase::WaitingProvider | GenerativePhase::Validating | GenerativePhase::Staged
    );
    // Body width in points: wide enough for the request fields, never wider than the screen.
    let body_width = (ctx.content_rect().width() - 48.0).clamp(240.0, 460.0);
    egui::Window::new(tr!("ed-generative-asset-title", "Generative assets"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            ui.set_width(body_width);
            ui.label(tr!(
                "ed-generative-asset-provider-trust",
                "Use a trusted model-provider tool. Credentials stay with that tool."
            ));

            // Provider picker over discovered tools; choosing a row fills tool and method.
            let picker_label = tr!("ed-generative-asset-picker", "Discovered provider");
            ui.label(&picker_label);
            let current_tool = form.providers.iter().find(|tool| tool.id == form.tool);
            let current = current_tool.and_then(|tool| {
                tool.methods
                    .iter()
                    .find(|method| method.name == form.method)
                    .map(|method| provider_item_text(tool, method))
            });
            let selected_text =
                current.unwrap_or_else(|| tr!("ed-generative-asset-picker-none", "Choose a provider tool…"));
            let picker = egui::ComboBox::from_id_salt("generative_asset_provider")
                .width(ui.available_width())
                .wrap_mode(egui::TextWrapMode::Truncate)
                .selected_text(selected_text)
                .show_ui(ui, |ui| {
                    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                    if form.providers.is_empty() {
                        ui.label(tr!(
                            "ed-generative-asset-picker-empty",
                            "No tool in .regia/tools/ declares a provider method."
                        ));
                    }
                    for tool in &form.providers {
                        for method in &tool.methods {
                            let selected = form.tool == tool.id && form.method == method.name;
                            if ui
                                .selectable_label(selected, provider_item_text(tool, method))
                                .clicked()
                            {
                                picked = Some((tool.id.clone(), method.name.clone()));
                            }
                        }
                    }
                });
            crate::a11y_bridge::name_node(&picker.response, &picker_label);
            if let Some(tool) = current_tool {
                ui.horizontal_wrapped(|ui| {
                    if tool.running {
                        ui.colored_label(
                            tokens.strong,
                            tr!("ed-generative-asset-tool-badge-running", "Tool running"),
                        );
                    } else {
                        ui.colored_label(
                            tokens.warn,
                            tr!("ed-generative-asset-tool-badge-stopped", "Tool stopped"),
                        );
                        if crate::agent_parity::action_button(ui, &crate::agent_parity::GENERATIVE_OPEN_TOOLS)
                            .clicked()
                        {
                            open_tools = Some(tool.id.clone());
                        }
                    }
                });
            }

            // Request.
            for (label, value) in [
                (tr!("ed-generative-asset-tool", "Provider tool"), &mut form.tool),
                (
                    tr!("ed-generative-asset-method", "Provider method"),
                    &mut form.method,
                ),
                (tr!("ed-generative-asset-model", "Model"), &mut form.model),
            ] {
                ui.horizontal_wrapped(|ui| {
                    ui.label(&label);
                    let response = ui.add(crate::controls::floor_text_line(ui, value));
                    crate::a11y_bridge::name_node(&response, &label);
                });
            }
            ui.horizontal_wrapped(|ui| {
                if crate::agent_parity::action_enabled(
                    ui,
                    !is_busy,
                    &crate::agent_parity::GENERATIVE_CONFIGURE,
                    None,
                )
                .clicked()
                {
                    action = Some(json!({
                        "action": "configure",
                        "tool": form.tool,
                        "method": form.method,
                        "model": form.model,
                    }));
                }
                if crate::agent_parity::action_enabled(
                    ui,
                    !is_busy && configured,
                    &crate::agent_parity::GENERATIVE_CLEAR_PROVIDER,
                    None,
                )
                .clicked()
                {
                    action = Some(json!({"action": "configure", "clear": true}));
                }
            });
            let prompt_label = tr!(
                "ed-generative-asset-prompt",
                "Prompt (sent to the configured provider)"
            );
            ui.label(&prompt_label);
            let prompt_resp = ui.text_edit_multiline(&mut form.prompt);
            crate::a11y_bridge::name_node(&prompt_resp, &prompt_label);
            ui.horizontal_wrapped(|ui| {
                let seed_label = tr!("ed-generative-asset-seed", "Seed");
                ui.label(&seed_label);
                let drag = ui.add(egui::DragValue::new(&mut form.seed));
                crate::a11y_audit::named_drag_value(drag, &seed_label, form.seed as f64);
            });
            if let Some((amount, currency, note)) = &estimate_view {
                let sentence = match note {
                    Some(note) => tr!(
                        "ed-generative-asset-estimate-note",
                        "The provider estimates { $amount } { $currency }. { $note }",
                        amount = amount.as_str(),
                        currency = currency.as_str(),
                        note = note.as_str()
                    ),
                    None => tr!(
                        "ed-generative-asset-estimate",
                        "The provider estimates { $amount } { $currency }.",
                        amount = amount.as_str(),
                        currency = currency.as_str()
                    ),
                };
                ui.label(sentence);
            }
            if crate::agent_parity::action_enabled(
                ui,
                configured && !is_busy,
                &crate::agent_parity::GENERATIVE_QUOTE,
                None,
            )
            .clicked()
            {
                action = Some(json!({
                    "action": "quote",
                    "prompt": form.prompt,
                    "seed": form.seed,
                }));
            }
            if crate::agent_parity::action_enabled(
                ui,
                configured && !is_busy,
                &crate::agent_parity::GENERATIVE_START,
                None,
            )
            .clicked()
            {
                action = Some(json!({
                    "action": "start",
                    "prompt": form.prompt,
                    "seed": form.seed,
                }));
            }
            ui.label(tr!(
                "ed-generative-asset-state",
                "State: { $state }",
                state = localized_phase(phase)
            ));
            if let Some(fraction) = progress {
                let percent = (fraction * 100.0).round() as u32;
                ui.add(egui::ProgressBar::new(fraction).text(tr!(
                    "ed-generative-asset-validating",
                    "Validating PNG ({ $percent }%)…",
                    percent = percent
                )));
            }

            // Review.
            if let Some(staged) = staged {
                ui.separator();
                ui.colored_label(tokens.strong, tr!("ed-generative-asset-review-heading", "Review"));
                ui.label(tr!(
                    "ed-generative-asset-review-source",
                    "{ $tool } — { $method }; model { $model }; seed { $seed }",
                    tool = staged.provider.tool.as_str(),
                    method = staged.provider.method.as_str(),
                    model = staged.provider.model.as_str(),
                    seed = staged.seed
                ));
                ui.label(tr!(
                    "ed-generative-asset-dimensions",
                    "{ $width } × { $height } pixels; { $bytes } bytes",
                    width = staged.width,
                    height = staged.height,
                    bytes = staged.png.len()
                ));
                ui.label(tr!(
                    "ed-generative-asset-license",
                    "Provider license: { $license }",
                    license = staged.license.as_str()
                ));
                let digest = staged.digest.as_str();
                ui.horizontal_wrapped(|ui| {
                    let short: String = digest.chars().take(16).collect();
                    ui.label(tr!(
                        "ed-generative-asset-digest",
                        "Digest { $digest }…",
                        digest = short
                    ));
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::GENERATIVE_COPY_DIGEST)
                        .clicked()
                    {
                        copy = Some(digest.to_owned());
                    }
                });
                let actual_label = tr!("ed-generative-asset-actual-pixels", "1:1 pixels");
                ui.checkbox(&mut form.actual_pixels, actual_label);
                if let Some((_, texture)) = &form.preview {
                    let preview_extent = (ui.spacing().interact_size.y * 16.0).clamp(192.0, 512.0);
                    if form.actual_pixels {
                        // One preview pixel per physical pixel: the size in points shrinks as
                        // ui_scale grows; a scroll area holds previews larger than the extent.
                        let size = texture.size_vec2() / ui.ctx().pixels_per_point();
                        egui::ScrollArea::both()
                            .id_salt("generative_asset_preview_actual")
                            .max_height(preview_extent)
                            .max_width(ui.available_width())
                            .show(ui, |ui| {
                                ui.add(egui::Image::new(texture).fit_to_exact_size(size));
                            });
                    } else {
                        let max_width = preview_extent.min(ui.available_width());
                        ui.add(egui::Image::new(texture).max_size(egui::vec2(max_width, preview_extent)));
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    let name_label = tr!("ed-generative-asset-new-name", "New asset name");
                    ui.label(&name_label);
                    let response = ui.add(crate::controls::floor_text_line(ui, &mut form.name));
                    crate::a11y_bridge::name_node(&response, &name_label);
                });
                let reviewed_label = tr!(
                    "ed-generative-asset-reviewed",
                    "I reviewed this image and its rights"
                );
                ui.checkbox(&mut form.reviewed, reviewed_label);
                let can_accept = form.reviewed && !form.name.trim().is_empty();
                if crate::agent_parity::action_enabled(
                    ui,
                    can_accept,
                    &crate::agent_parity::GENERATIVE_ACCEPT,
                    None,
                )
                .clicked()
                {
                    action = Some(json!({
                        "action": "accept",
                        "name": form.name,
                        "confirm": true,
                    }));
                }
                ui.colored_label(
                    tokens.muted,
                    tr!(
                        "ed-generative-asset-review",
                        "Review the image and its rights before accepting. Provenance stays pending."
                    ),
                );
            }
            if crate::agent_parity::action_button(ui, &crate::agent_parity::GENERATIVE_DISCARD).clicked() {
                action = Some(json!({"action": "discard"}));
            }

            // Errors: a localized recovery line, then the machine-readable code.
            if let Some(code) = session_error {
                ui.colored_label(tokens.error, error_recovery_text(code));
                ui.colored_label(
                    tokens.muted,
                    tr!("ed-generative-asset-error-code", "Error: { $code }", code = code),
                );
            }
            if let Some(code) = form.last_error_code.as_deref() {
                if session_error != Some(code) {
                    ui.colored_label(tokens.error, error_recovery_text(code));
                    ui.colored_label(
                        tokens.muted,
                        tr!("ed-generative-asset-error-code", "Error: { $code }", code = code),
                    );
                }
            } else if !form.message.is_empty() {
                ui.colored_label(tokens.error, &form.message);
            }

            // History, newest first; only the visible rows are drawn.
            let history_len = session.map_or(0, GenerativeSession::history_len);
            if history_len > 0 {
                ui.separator();
                ui.colored_label(
                    tokens.strong,
                    tr!("ed-generative-asset-history", "History (newest first)"),
                );
                let line_height = ui.spacing().interact_size.y;
                let row_height = line_height * 2.0 + ui.spacing().item_spacing.y;
                let history_height = (row_height + ui.spacing().item_spacing.y) * history_len.min(6) as f32;
                egui::ScrollArea::vertical()
                    .id_salt("generative_asset_history")
                    .min_scrolled_height(history_height)
                    .max_height(history_height)
                    .show_rows(ui, row_height, history_len, |ui, rows| {
                        let _span = tracing::trace_span!("generative_asset_history_rows").entered();
                        let Some(session) = session else {
                            return;
                        };
                        for row in rows {
                            let Some(entry) = history_len
                                .checked_sub(row + 1)
                                .and_then(|index| session.history.get(index))
                            else {
                                continue;
                            };
                            ui.push_id(entry.seq, |ui| {
                                ui.vertical(|ui| {
                                    if let Some(row_action) = history_row(ui, entry, &tokens, line_height) {
                                        action = Some(row_action);
                                    }
                                });
                            });
                        }
                    });
            }
        });
    if let Some((tool, method)) = picked {
        form.tool = tool;
        form.method = method;
    }
    if let Some(tool) = open_tools {
        let mut host = world.get_resource_or_insert_with(ToolHost::default);
        host.selected = Some(tool);
        host.focus_panel = true;
    }
    if (action.is_some() || copy.is_some()) && form.last_action_frame != Some(frame) {
        form.last_action_frame = Some(frame);
        if let Some(text) = copy {
            ctx.copy_text(text);
        }
        if let Some(action) = action {
            match handle(world, &action) {
                Ok(_) => {
                    form.message.clear();
                    form.last_error_code = None;
                }
                Err(error) => {
                    let code = error_code_of(&error);
                    form.message = error_recovery_text(&code);
                    form.last_error_code = Some(code);
                }
            }
        }
    }
    form.open = open;
    let post_phase = world
        .get_resource::<GenerativeSession>()
        .map_or(phase, GenerativeSession::phase);
    if matches!(
        post_phase,
        GenerativePhase::WaitingProvider | GenerativePhase::Validating
    ) {
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
    }
    world.insert_resource(form);
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_agent::extension::DeferredReply;

    #[derive(Resource)]
    struct Answer {
        reply: DeferredReply,
        params: Value,
    }

    fn provider(world: &mut World, params: &Value, reply: DeferredReply) -> Result<(), RpcError> {
        world.insert_resource(Answer {
            reply,
            params: params.clone(),
        });
        Ok(())
    }

    fn world(root: &Path) -> World {
        let mut world = World::new();
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.to_path_buf()),
        });
        crate::agent_ext::install(&mut world);
        let (schema, _) = crate::tools::agent::deferred_methods()
            .into_iter()
            .find(|(s, _)| s.name == "editor.tool_call")
            .expect("tool call");
        world
            .resource_mut::<regia_agent::extension::AgentExtension>()
            .register_deferred(schema, provider);
        let mut permissions = regia_agent::AgentPermissions::default();
        permissions.config.permissions.insert("tools".into());
        world.insert_resource(permissions);
        world
    }

    fn source(root: &Path) -> String {
        std::fs::create_dir_all(root.join(".regia/generative")).expect("staging");
        let path = ".regia/generative/provider.png";
        let mut bytes = vec![];
        {
            let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("header");
            writer.write_image_data(&[10, 20, 30, 255]).expect("pixel");
            writer.finish().expect("finish");
        }
        std::fs::write(root.join(path), bytes).expect("source");
        path.into()
    }

    fn configure(world: &mut World) {
        handle(
            world,
            &json!({"action":"configure","tool":"local-provider","method":"texture.generate","model":"user-model"}),
        )
        .expect("configure");
    }

    fn stage_for_test(
        root: &Path,
        provider: ProviderConfig,
        seed: u64,
        prompt_hash: String,
        result: Value,
    ) -> Result<StagedAsset, RpcError> {
        let validated = validate_output_path(root, result)?;
        decode_and_stage_file(validated, provider, seed, prompt_hash, None, None)
    }

    #[test]
    fn generative_provider_stage_accept_preserves_reviewed_bytes_and_provenance() {
        let root = regia_test_utils::TempDir::new("generative_workflow");
        let path = source(&root);
        let mut world = world(&root);
        configure(&mut world);
        assert_eq!(
            handle(
                &mut world,
                &json!({"action":"start","prompt":"stone tiles","seed":17})
            )
            .expect("start")["state"],
            "pending"
        );
        let answer = world
            .remove_resource::<Answer>()
            .expect("provider received request");
        assert_eq!(
            answer.params["params"],
            json!({"prompt":"stone tiles","model":"user-model","seed":17})
        );
        assert!(answer.reply.send(Ok(json!({"path":path,"license":"CC0-1.0"}))));
        tick(&mut world);
        let staged = handle(&mut world, &json!({})).expect("stage");
        assert_eq!(staged["state"], "staged");
        assert_eq!(staged["asset"]["width"], 1);
        assert!(!staged.to_string().contains("stone tiles"));
        assert!(handle(&mut world, &json!({"action":"accept","name":"stone"})).is_err());
        std::fs::write(root.join(&path), b"changed after review").expect("replace provider output");
        let accepted = handle(
            &mut world,
            &json!({"action":"accept","name":"stone","confirm":true}),
        )
        .expect("accept");
        let asset = root.join(accepted["path"].as_str().expect("present"));
        let image = image::load_from_memory(&std::fs::read(&asset).expect("published"))
            .expect("valid PNG")
            .into_rgba8();
        assert_eq!(image.get_pixel(0, 0).0, [10, 20, 30, 255]);
        let meta_bytes = std::fs::read(regia_asset::meta_path_for(&asset)).expect("meta");
        let meta = regia_asset::MetaSidecar::from_ron(&meta_bytes).expect("provenance");
        let provenance = meta.provenance.expect("present");
        assert_eq!(provenance.model.as_deref(), Some("user-model"));
        assert_eq!(provenance.seed, Some(17));
        assert_eq!(provenance.reviewer, regia_asset::ReviewerState::Pending);
        assert_eq!(provenance.extensions["license"], "CC0-1.0");
        assert!(
            !String::from_utf8(meta_bytes)
                .expect("RON")
                .contains("stone tiles")
        );
        assert!(
            handle(
                &mut world,
                &json!({"action":"accept","name":"stone","confirm":true})
            )
            .is_err()
        );
    }

    #[test]
    fn generative_discard_ignores_late_replies_and_project_change_drops_provider() {
        let root = regia_test_utils::TempDir::new("generative_cancel");
        let path = source(&root);
        let mut world = world(&root);
        configure(&mut world);
        handle(&mut world, &json!({"action":"start","prompt":"test"})).expect("start");
        let answer = world.remove_resource::<Answer>().expect("request");
        handle(&mut world, &json!({"action":"discard"})).expect("discard");
        assert!(!answer.reply.send(Ok(json!({"path":path,"license":"CC0-1.0"}))));
        tick(&mut world);
        assert_eq!(handle(&mut world, &json!({})).expect("idle")["state"], "idle");
        let other = regia_test_utils::TempDir::new("generative_other_project");
        world.resource_mut::<crate::agent_ext::EditorProject>().root = Some(other.to_path_buf());
        tick(&mut world);
        assert_eq!(
            handle(&mut world, &json!({})).expect("reset")["configured"],
            false
        );
        assert!(!root.join("assets").exists());
        assert!(!other.join("assets").exists());
    }

    #[test]
    fn generative_validation_refuses_bad_outputs_and_preserves_existing_files() {
        let root = regia_test_utils::TempDir::new("generative_bad_output");
        let path = source(&root);
        let provider = ProviderConfig {
            tool: "provider".into(),
            method: "generate".into(),
            model: "model".into(),
        };
        for output in [
            json!({"path":"../escape.png","license":"CC0-1.0"}),
            json!({"path":path}),
            json!({"path":path,"license":""}),
            json!({"path":path,"license":"CC0-1.0","api_key":"refuse-this-field"}),
        ] {
            assert!(stage_for_test(&root, provider.clone(), 0, String::new(), output).is_err());
        }
        let staged = stage_for_test(
            &root,
            provider.clone(),
            0,
            String::new(),
            json!({"path":path,"license":"CC0-1.0"}),
        )
        .expect("stage");
        std::fs::create_dir_all(root.join("assets/generated/taken")).expect("existing");
        std::fs::write(root.join("assets/generated/taken/keep"), b"keep").expect("existing file");
        assert!(accept_files(&root, &staged, "taken").is_err());
        assert_eq!(
            std::fs::read(root.join("assets/generated/taken/keep")).expect("retained"),
            b"keep"
        );
        std::fs::write(root.join(&path), b"not PNG").expect("corrupt");
        assert!(
            stage_for_test(
                &root,
                provider,
                0,
                String::new(),
                json!({"path":path,"license":"CC0-1.0"})
            )
            .is_err()
        );
    }

    #[cfg(unix)]
    #[test]
    fn generative_validation_refuses_symlinked_provider_files() {
        let root = regia_test_utils::TempDir::new("generative_symlink");
        let path = source(&root);
        std::os::unix::fs::symlink(root.join(&path), root.join(".regia/generative/link.png")).expect("link");
        let provider = ProviderConfig {
            tool: "provider".into(),
            method: "generate".into(),
            model: "model".into(),
        };
        assert!(
            stage_for_test(
                &root,
                provider,
                0,
                String::new(),
                json!({"path":".regia/generative/link.png","license":"CC0-1.0"})
            )
            .is_err()
        );
    }

    #[test]
    fn generative_preview_downsampler_preserves_aspect_and_averages_box() {
        // 1024x512 -> 512x256 with uniform color stays exact.
        let mut rgba = Vec::with_capacity(1024 * 512 * 4);
        for _ in 0..(1024 * 512) {
            rgba.extend_from_slice(&[64, 128, 192, 255]);
        }
        let preview = build_preview(&rgba, 1024, 512);
        assert_eq!(preview.width, 512);
        assert_eq!(preview.height, 256);
        assert_eq!(preview.rgba.len(), 512 * 256 * 4);
        assert_eq!(&preview.rgba[0..4], &[64, 128, 192, 255]);

        // Tall aspect ratio 256x1024 -> 128x512.
        let tall = build_preview(&rgba, 256, 1024);
        assert_eq!(tall.width, 128);
        assert_eq!(tall.height, 512);
    }

    #[test]
    fn generative_history_is_capped_at_max_entries() {
        let mut session = GenerativeSession::default();
        for i in 0..(MAX_HISTORY_ENTRIES + 10) {
            session.push_history(GenerativeHistoryEntry {
                seq: 0,
                outcome: HistoryOutcome::Discarded,
                provider_tool: "t".into(),
                provider_method: "m".into(),
                model: "mdl".into(),
                seed: i as u64,
                prompt_hash: "h".into(),
                license: None,
                width: None,
                height: None,
                digest: None,
                asset_path: None,
                asset_id: None,
                error_code: None,
            });
        }
        assert_eq!(session.history_len(), MAX_HISTORY_ENTRIES);
        assert_eq!(
            session.history().next().expect("oldest").seed,
            10,
            "oldest entries drop first past cap"
        );
        assert_eq!(
            session.history().next_back().expect("newest").seed,
            (MAX_HISTORY_ENTRIES + 9) as u64
        );
    }

    #[test]
    fn generative_quote_shows_the_estimate_and_start_stays_unchanged() {
        let root = regia_test_utils::TempDir::new("generative_quote");
        let mut world = world(&root);
        configure(&mut world);
        let quoted = handle(
            &mut world,
            &json!({"action":"quote","prompt":"stone tiles","seed":17}),
        )
        .expect("quote");
        assert_eq!(quoted["state"], "pending");
        let answer = world
            .remove_resource::<Answer>()
            .expect("provider received quote");
        assert_eq!(
            answer.params["params"],
            json!({"quote":true,"prompt":"stone tiles","model":"user-model","seed":17})
        );
        assert_eq!(answer.params["timeout_ms"], 30_000);
        assert!(answer.reply.send(Ok(json!({
            "estimate": {"amount":"0.042","currency":"usd","note":"rough"}
        }))));
        tick(&mut world);
        let status = handle(&mut world, &json!({})).expect("status");
        assert_eq!(status["phase"], "idle");
        assert_eq!(status["estimate"]["amount"], "0.042");
        assert_eq!(status["estimate"]["currency"], "USD");
        assert!(
            status["estimate"]["text"]
                .as_str()
                .unwrap_or("")
                .contains("The provider estimates")
        );
        let started = handle(
            &mut world,
            &json!({"action":"start","prompt":"stone tiles","seed":17}),
        )
        .expect("start");
        assert_eq!(started["state"], "pending");
        let start = world
            .remove_resource::<Answer>()
            .expect("provider received start");
        assert_eq!(
            start.params["params"],
            json!({"prompt":"stone tiles","model":"user-model","seed":17})
        );
        assert_eq!(start.params["timeout_ms"], PROVIDER_CALL_TIMEOUT_MS);
    }

    #[test]
    fn generative_quote_without_an_estimate_still_allows_start() {
        let root = regia_test_utils::TempDir::new("generative_quote_plain");
        let path = source(&root);
        let mut world = world(&root);
        configure(&mut world);
        handle(&mut world, &json!({"action":"quote","prompt":"stone"})).expect("quote");
        let answer = world.remove_resource::<Answer>().expect("quote request");
        assert!(answer.reply.send(Ok(json!({"path":path,"license":"CC0-1.0"}))));
        tick(&mut world);
        let status = handle(&mut world, &json!({})).expect("status");
        assert!(status.get("estimate").is_none(), "{status}");
        assert!(status.get("error").is_none(), "{status}");
        assert_eq!(status["phase"], "idle");
        let started = handle(&mut world, &json!({"action":"start","prompt":"stone"})).expect("start");
        assert_eq!(started["state"], "pending");
    }

    #[test]
    fn generative_quote_rejects_a_bad_estimate_and_a_tool_error() {
        let root = regia_test_utils::TempDir::new("generative_quote_bad");
        let mut world = world(&root);
        configure(&mut world);
        handle(&mut world, &json!({"action":"quote","prompt":"stone"})).expect("quote");
        let answer = world.remove_resource::<Answer>().expect("quote request");
        assert!(answer.reply.send(Ok(json!({
            "estimate": {"amount":"1.2.3","currency":"USD"}
        }))));
        tick(&mut world);
        let status = handle(&mut world, &json!({})).expect("status");
        assert_eq!(status["error"], "generative_quote_failed");

        handle(&mut world, &json!({"action":"discard"})).expect("discard");
        handle(&mut world, &json!({"action":"quote","prompt":"stone"})).expect("quote again");
        let answer = world.remove_resource::<Answer>().expect("second quote");
        assert!(
            answer
                .reply
                .send(Err(bad("generative_provider_failed", "provider failed",)))
        );
        tick(&mut world);
        let status = handle(&mut world, &json!({})).expect("status");
        assert_eq!(status["error"], "generative_quote_failed");
        assert_eq!(status["history_count"], 0);
    }

    /// A `{"pending": job}` reply stays in the provider phase. The next tick polls that job.
    /// A later path reply stages. The call budget is the tool maximum, not 120 seconds.
    #[test]
    fn a_pending_job_is_polled_on_a_later_tick_and_then_stages() {
        let root = regia_test_utils::TempDir::new("generative_pending_job");
        let path = source(&root);
        let mut world = world(&root);
        configure(&mut world);
        let started = handle(
            &mut world,
            &json!({"action":"start","prompt":"stone tiles","seed":17}),
        )
        .expect("start");
        assert_eq!(started["state"], "pending");
        assert_eq!(started["phase"], "provider");
        let first = world
            .remove_resource::<Answer>()
            .expect("provider received the start");
        assert_eq!(first.params["timeout_ms"], PROVIDER_CALL_TIMEOUT_MS);
        assert_ne!(first.params["timeout_ms"], 120_000);
        assert_eq!(
            first.params["params"],
            json!({"prompt":"stone tiles","model":"user-model","seed":17})
        );
        assert!(first.reply.send(Ok(json!({"pending":"job-9"}))));
        tick(&mut world);
        assert!(
            world.get_resource::<Answer>().is_none(),
            "the tick that records the job does not poll it"
        );
        let waiting = handle(&mut world, &json!({})).expect("status polls the job");
        assert_eq!(waiting["state"], "pending");
        assert_eq!(waiting["phase"], "provider");
        assert_eq!(waiting["job"], "job-9");
        assert!(waiting.get("asset").is_none(), "a pending job is not staged");
        let poll = world.remove_resource::<Answer>().expect("the later tick polls");
        assert_eq!(poll.params["params"], json!({"job":"job-9"}));
        assert!(poll.params["params"].get("prompt").is_none());
        assert_eq!(poll.params["timeout_ms"], PROVIDER_CALL_TIMEOUT_MS);
        assert_eq!(poll.params["tool"], "local-provider");
        assert_eq!(poll.params["method"], "texture.generate");
        tick(&mut world);
        tick(&mut world);
        assert!(
            world.get_resource::<Answer>().is_none(),
            "a poll already in flight is not sent again"
        );
        assert_eq!(
            handle(&mut world, &json!({})).expect("still waiting")["state"],
            "pending"
        );
        assert!(poll.reply.send(Ok(json!({"pending":"job-10"}))));
        tick(&mut world);
        assert!(
            world.get_resource::<Answer>().is_none(),
            "a new job id waits one tick"
        );
        let again = handle(&mut world, &json!({})).expect("polls the new id");
        assert_eq!(again["job"], "job-10");
        assert_eq!(again["state"], "pending");
        let poll = world.remove_resource::<Answer>().expect("job-10 poll");
        assert_eq!(poll.params["params"], json!({"job":"job-10"}));
        assert!(poll.reply.send(Ok(json!({"path": path, "license": "CC0-1.0"}))));
        tick(&mut world);
        let staged = handle(&mut world, &json!({})).expect("staged");
        assert_eq!(staged["state"], "staged");
        assert_eq!(staged["phase"], "staged");
        assert!(staged.get("job").is_none(), "a finished job leaves the status");
        assert_eq!(staged["asset"]["width"], 1);
    }

    /// A pending object with another field, or a job id that is not one token, is not staged.
    #[test]
    fn a_pending_reply_with_extra_fields_or_a_bad_job_id_is_not_staged() {
        let bad = [
            json!({"pending":"job-9","path":".regia/generative/provider.png"}),
            json!({"pending":"../job"}),
            json!({"pending":"a/b"}),
            json!({"pending":"a\\b"}),
            json!({"pending":""}),
            json!({"pending":"job 9"}),
            json!({"pending": 1}),
        ];
        for reply in bad {
            let root = regia_test_utils::TempDir::new("generative_pending_bad");
            let _path = source(&root);
            let mut world = world(&root);
            configure(&mut world);
            handle(&mut world, &json!({"action":"start","prompt":"stone"})).expect("start");
            let answer = world.remove_resource::<Answer>().expect("request");
            assert!(answer.reply.send(Ok(reply)));
            tick(&mut world);
            let status = handle(&mut world, &json!({})).expect("failed");
            assert_eq!(status["state"], "failed", "{status}");
            assert_eq!(status["error"], "generative_bad_output");
            assert!(status.get("job").is_none());
            assert!(status.get("asset").is_none());
            assert!(!root.join("assets").exists());
        }
    }
}
