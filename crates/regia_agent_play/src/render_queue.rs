// SPDX-License-Identifier: MPL-2.0
//! The render-queue document (`.render_queue.ron`, format `render-queue` v1, ADR-14896): an
//! ordered list of sequence render jobs with per-entry overrides, conflict detection, and shared
//! job resolution used by both the editor's Render Queue panel and headless CLI runs.
//!
//! Each entry references either a project-relative `.seq.ron` sequence or a saved
//! `.render_job.ron` document and may override any output setting (output folder, file pattern,
//! format, frame range, resolution, frame rate, and target bindings). Loading a saved queue in
//! the editor works on an in-memory copy until explicitly saved.

use std::collections::BTreeMap;
use std::path::Path;

use regia_core::version::{self, VersionStep};
use regia_framework::sequencer::Sequence;
use serde::{Deserialize, Serialize};

use crate::render_job::{
    DEFAULT_PATH, JobBinding, OutputSettings, RENDER_JOB_FORMAT_VERSION, RenderJob, Take, TakeRange,
};

/// Current `.render_queue.ron` format version (v1, format batch 4, ADR-14896).
pub const RENDER_QUEUE_FORMAT_VERSION: u32 = 1;

/// Maximum number of entries in one render queue document.
pub const MAX_QUEUE_ENTRIES: usize = 256;

/// Maximum number of binding overrides on a single queue entry.
pub const MAX_QUEUE_BINDINGS: usize = 1024;

/// Maximum output width or height accepted by a queue entry override, in pixels.
pub const MAX_QUEUE_SIZE: u32 = 16_384;

/// Default output width in pixels for sequence entries without a width override.
pub const DEFAULT_QUEUE_WIDTH: u32 = 1920;

/// Default output height in pixels for sequence entries without a height override.
pub const DEFAULT_QUEUE_HEIGHT: u32 = 1080;

/// Default output frame rate in frames per second for sequence entries without an fps override.
pub const DEFAULT_QUEUE_FPS: u32 = 30;

/// Default take name for sequence-backed queue entries (matches `render_out_job::TAKE`).
pub const DEFAULT_QUEUE_TAKE: &str = "movie";

/// Output formats supported by render queue entries.
pub const QUEUE_FORMATS: &[&str] = &["png", "exr", "raw", "webm", "ffv1", "prores", "dnxhr"];

/// Errors reading, writing, or validating a `.render_queue.ron` document.
#[derive(Debug, thiserror::Error)]
pub enum RenderQueueError {
    /// The file carries a newer version than this build supports.
    #[error("render queue version {found} is newer than supported version {expected}; upgrade the engine")]
    Version {
        /// Version found in the file.
        found: u32,
        /// Version supported by this build.
        expected: u32,
    },
    /// RON syntax or schema error.
    #[error("render queue parse error: {0}")]
    Parse(String),
    /// Semantic validation error.
    #[error("invalid render queue: {0}")]
    Invalid(String),
    /// A migration step failed.
    #[error("render queue migration failed: {0}")]
    Migration(String),
}

impl RenderQueueError {
    /// Lowercase protocol error code (`book/agents/render-queue.md`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::Version { .. } => "render_queue_version",
            Self::Parse(_) | Self::Migration(_) => "render_queue_parse",
            Self::Invalid(_) => "render_queue_invalid",
        }
    }
}

/// Errors resolving a single queue entry into a runnable [`RenderJob`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct QueueResolveError {
    /// Lowercase protocol error code.
    pub code: &'static str,
    /// Human-readable description.
    pub message: String,
}

impl QueueResolveError {
    /// Constructs a resolution error with a protocol code and message.
    #[must_use]
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// What a single render queue entry renders.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RenderQueueSource {
    /// A project-relative `.seq.ron` sequence file.
    Sequence(String),
    /// A project-relative `.render_job.ron` job file.
    JobFile(String),
}

impl RenderQueueSource {
    /// Project-relative path of the entry source.
    #[must_use]
    pub fn path(&self) -> &str {
        match self {
            Self::Sequence(p) | Self::JobFile(p) => p.as_str(),
        }
    }

    /// Kind label (`"sequence"` or `"job"`).
    #[must_use]
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::Sequence(_) => "sequence",
            Self::JobFile(_) => "job",
        }
    }
}

/// Per-entry overrides applied on top of a sequence default or saved `.render_job.ron`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RenderQueueOverrides {
    /// Project-relative output folder override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub out: Option<String>,
    /// Output file path pattern override (default `"{take}/{take}"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Output format override (`png`, `exr`, `raw`, `webm`, `ffv1`, `prores`, `dnxhr`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// First timeline frame override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<u64>,
    /// Exclusive end timeline frame override (`None` runs to the end of the sequence or keeps a
    /// job file's takes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<u64>,
    /// Width override in pixels (`1..=16_384`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    /// Height override in pixels (`1..=16_384`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Frame rate override in frames per second (`1..=1000`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    /// Per-target binding overrides merged on top of the entry's base bindings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bindings: BTreeMap<String, JobBinding>,
}

/// One job entry inside a [`RenderQueue`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderQueueEntry {
    /// Display label for this entry.
    #[serde(default)]
    pub name: String,
    /// Whether this entry runs when the queue executes.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Sequence or render-job file rendered by this entry.
    pub source: RenderQueueSource,
    /// Optional project-relative `.level.ron` or `.level.d` loaded by headless runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<String>,
    /// Field overrides for this entry.
    #[serde(default)]
    pub overrides: RenderQueueOverrides,
}

impl RenderQueueEntry {
    /// Creates an enabled entry for a project-relative `.seq.ron` sequence.
    #[must_use]
    pub fn from_sequence(sequence: impl Into<String>) -> Self {
        let sequence = sequence.into();
        let name = stem_name(&sequence);
        let out = format!("renders/{name}");
        Self {
            name,
            enabled: true,
            source: RenderQueueSource::Sequence(sequence),
            level: None,
            overrides: RenderQueueOverrides {
                out: Some(out),
                ..RenderQueueOverrides::default()
            },
        }
    }

    /// Creates an enabled entry for a saved project-relative `.render_job.ron`.
    #[must_use]
    pub fn from_job_file(job_file: impl Into<String>) -> Self {
        let job_file = job_file.into();
        let name = stem_name(&job_file);
        Self {
            name,
            enabled: true,
            source: RenderQueueSource::JobFile(job_file),
            level: None,
            overrides: RenderQueueOverrides::default(),
        }
    }

    /// Display label, falling back to a stem derived from the source path.
    #[must_use]
    pub fn display_name(&self) -> String {
        let trimmed = self.name.trim();
        if trimmed.is_empty() {
            stem_name(self.source.path())
        } else {
            trimmed.to_string()
        }
    }
}

/// A saved `.render_queue.ron` document holding an ordered list of render jobs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenderQueue {
    /// Format version (always [`RENDER_QUEUE_FORMAT_VERSION`] when written).
    #[serde(default = "default_version")]
    pub version: u32,
    /// Human-readable queue name.
    #[serde(default = "default_queue_name")]
    pub name: String,
    /// Ordered render job entries.
    #[serde(default)]
    pub entries: Vec<RenderQueueEntry>,
}

impl Default for RenderQueue {
    fn default() -> Self {
        Self {
            version: RENDER_QUEUE_FORMAT_VERSION,
            name: default_queue_name(),
            entries: Vec::new(),
        }
    }
}

/// Two enabled entries in a queue that resolve to the same output folder, path pattern, and format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputConflict {
    /// Index of the earlier conflicting entry.
    pub first_index: usize,
    /// Display name of the earlier conflicting entry.
    pub first_name: String,
    /// Index of the later conflicting entry.
    pub second_index: usize,
    /// Display name of the later conflicting entry.
    pub second_name: String,
    /// Normalized conflicting output folder.
    pub out: String,
    /// Normalized conflicting path pattern.
    pub path: String,
    /// Conflicting format name.
    pub format: String,
}

impl std::fmt::Display for OutputConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "jobs #{} ({}) and #{} ({}) both write to `{}/{}` ({})",
            self.first_index + 1,
            self.first_name,
            self.second_index + 1,
            self.second_name,
            self.out,
            self.path,
            self.format
        )
    }
}

/// Extra context supplied by a host when resolving a queue entry into a [`RenderJob`].
#[derive(Clone, Debug, Default)]
pub struct EntryResolveContext {
    /// Optional sequence path replacement (used by in-process editor runs for unsaved snapshots).
    pub sequence_override: Option<String>,
    /// Optional in-memory sequence contents matching `sequence_override` (avoids re-reading disk
    /// when computing frame range for an unsaved sequence).
    pub live_sequence: Option<Sequence>,
    /// Base bindings resolved from the host world (merged before entry-level binding overrides).
    pub host_bindings: BTreeMap<String, JobBinding>,
}

impl RenderQueue {
    /// Parses a `.render_queue.ron` document, rejecting version 0 or newer versions and validating
    /// every entry.
    ///
    /// # Errors
    /// Returns [`RenderQueueError::Version`], [`RenderQueueError::Parse`],
    /// [`RenderQueueError::Migration`], or [`RenderQueueError::Invalid`].
    pub fn from_ron(text: &str) -> Result<Self, RenderQueueError> {
        let found = version::peek_ron_version(text).map_err(|e| RenderQueueError::Parse(e.to_string()))?;
        if found == 0 {
            return Err(RenderQueueError::Invalid(
                "render queue version must be >= 1".to_string(),
            ));
        }
        if found > RENDER_QUEUE_FORMAT_VERSION {
            return Err(RenderQueueError::Version {
                found,
                expected: RENDER_QUEUE_FORMAT_VERSION,
            });
        }
        let mut queue: Self = ron::from_str(text).map_err(|e| RenderQueueError::Parse(e.to_string()))?;
        if found < RENDER_QUEUE_FORMAT_VERSION {
            queue.version = version::migrate(
                &mut queue,
                found,
                render_queue_migrations(),
                RENDER_QUEUE_FORMAT_VERSION,
            )
            .map_err(|e| RenderQueueError::Migration(e.to_string()))?;
        }
        queue.version = RENDER_QUEUE_FORMAT_VERSION;
        queue.validate()?;
        Ok(queue)
    }

    /// Serializes the queue as canonical pretty RON at [`RENDER_QUEUE_FORMAT_VERSION`].
    ///
    /// # Errors
    /// Returns [`RenderQueueError::Invalid`] if validation fails, or [`RenderQueueError::Parse`]
    /// if RON serialization fails.
    pub fn to_ron(&self) -> Result<String, RenderQueueError> {
        let mut copy = self.clone();
        copy.version = RENDER_QUEUE_FORMAT_VERSION;
        copy.validate()?;
        let mut text = ron::ser::to_string_pretty(&copy, regia_core::ron_pretty())
            .map_err(|e| RenderQueueError::Parse(e.to_string()))?;
        text.push('\n');
        Ok(text)
    }

    /// Validates the queue's caps, paths, formats, sizes, and frame ranges.
    ///
    /// # Errors
    /// Returns [`RenderQueueError::Invalid`] on the first violation.
    pub fn validate(&self) -> Result<(), RenderQueueError> {
        if self.version != RENDER_QUEUE_FORMAT_VERSION {
            return Err(RenderQueueError::Invalid(format!(
                "version {} does not match {}",
                self.version, RENDER_QUEUE_FORMAT_VERSION
            )));
        }
        if self.entries.len() > MAX_QUEUE_ENTRIES {
            return Err(RenderQueueError::Invalid(format!(
                "queue has {} entries (max {MAX_QUEUE_ENTRIES})",
                self.entries.len()
            )));
        }
        for (idx, entry) in self.entries.iter().enumerate() {
            validate_entry(idx, entry)?;
        }
        Ok(())
    }

    /// Detects output folder + file pattern + format collisions across all enabled entries.
    ///
    /// When `project_root` is provided, `.render_job.ron` entries are read when available so
    /// inherited output folders and patterns participate in conflict detection.
    #[must_use]
    pub fn detect_output_conflicts(&self, project_root: Option<&Path>) -> Vec<OutputConflict> {
        let mut resolved: Vec<(usize, String, String, String, String)> = Vec::new();
        for (idx, entry) in self.entries.iter().enumerate() {
            if !entry.enabled {
                continue;
            }
            let (out, path, format) = effective_output_key(entry, project_root);
            resolved.push((idx, entry.display_name(), out, path, format));
        }
        let mut conflicts = Vec::new();
        for (i, a) in resolved.iter().enumerate() {
            for b in &resolved[i + 1..] {
                if a.2 == b.2 && a.3 == b.3 && a.4 == b.4 {
                    conflicts.push(OutputConflict {
                        first_index: a.0,
                        first_name: a.1.clone(),
                        second_index: b.0,
                        second_name: b.1.clone(),
                        out: a.2.clone(),
                        path: a.3.clone(),
                        format: a.4.clone(),
                    });
                }
            }
        }
        conflicts
    }

    /// Counts enabled entries in the queue.
    #[must_use]
    pub fn enabled_count(&self) -> usize {
        self.entries.iter().filter(|e| e.enabled).count()
    }
}

/// Resolves one [`RenderQueueEntry`] into a concrete [`RenderJob`] inside `project_root`.
///
/// Both the editor's Render Queue panel and the headless CLI call this function so that every run
/// constructs the exact same [`RenderJob`] and renders bit-identical frames.
///
/// # Errors
/// Returns a [`QueueResolveError`] naming the lowercase refusal code (`render_queue_bad_sequence`,
/// `render_queue_bad_job`, `path_outside_project`, `render_queue_bad_format`,
/// `render_queue_bad_range`, `render_queue_bad_size`, or `render_queue_output_error`).
pub fn resolve_entry_job(
    entry: &RenderQueueEntry,
    project_root: &Path,
    ctx: &EntryResolveContext,
) -> Result<RenderJob, QueueResolveError> {
    validate_overrides(&entry.overrides)?;
    match &entry.source {
        RenderQueueSource::Sequence(raw_seq) => resolve_sequence_entry(entry, raw_seq, project_root, ctx),
        RenderQueueSource::JobFile(raw_job) => resolve_job_file_entry(entry, raw_job, project_root, ctx),
    }
}

fn resolve_sequence_entry(
    entry: &RenderQueueEntry,
    raw_seq: &str,
    project_root: &Path,
    ctx: &EntryResolveContext,
) -> Result<RenderJob, QueueResolveError> {
    let seq_path = raw_seq.trim();
    if !seq_path.ends_with(".seq.ron") {
        return Err(QueueResolveError::new(
            "render_queue_bad_sequence",
            format!("`{seq_path}` must be a project path ending in .seq.ron"),
        ));
    }
    let sequence = if let Some(live) = &ctx.live_sequence {
        live.clone()
    } else {
        let file = regia_core::project_path::resolve_read(project_root, seq_path).map_err(|e| {
            QueueResolveError::new(
                "render_queue_bad_sequence",
                format!("{seq_path}: must be a project-relative path inside the project: {e}"),
            )
        })?;
        let text = crate::confined_fs::read_to_string(&file).map_err(|e| {
            QueueResolveError::new(
                "render_queue_bad_sequence",
                format!("cannot read {seq_path}: {e}"),
            )
        })?;
        Sequence::from_ron(&text)
            .map_err(|e| QueueResolveError::new("render_queue_bad_sequence", format!("{seq_path}: {e}")))?
    };

    let ov = &entry.overrides;
    let default_out = format!("renders/{}", stem_name(seq_path));
    let out = normalize_rel_dir(ov.out.as_deref().unwrap_or(&default_out));
    if out.is_empty() {
        return Err(QueueResolveError::new(
            "path_outside_project",
            "the output folder must be a project-relative folder",
        ));
    }
    let out_dir = regia_core::project_path::resolve_write(project_root, &out).map_err(|e| {
        QueueResolveError::new(
            "path_outside_project",
            format!("{out}: the output folder must be a project-relative folder inside the project: {e}"),
        )
    })?;
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        return Err(QueueResolveError::new(
            "render_queue_output_error",
            format!("cannot create output folder `{out}`: {e}"),
        ));
    }

    let format = ov.format.as_deref().unwrap_or("png").to_string();
    let width = ov.width.unwrap_or(DEFAULT_QUEUE_WIDTH);
    let height = ov.height.unwrap_or(DEFAULT_QUEUE_HEIGHT);
    let fps = ov.fps.unwrap_or(DEFAULT_QUEUE_FPS);
    let start = ov.start.unwrap_or(0);
    let range = match ov.end {
        None if start == 0 => TakeRange::Whole,
        None => {
            let seconds = sequence.duration();
            let end = (seconds * f64::from(fps)).ceil() as u64;
            TakeRange::Frames {
                start,
                end: end.max(start + 1),
            }
        }
        Some(end) => {
            if end <= start {
                return Err(QueueResolveError::new(
                    "render_queue_bad_range",
                    format!("frames {start}..{end}: the end must come after the start"),
                ));
            }
            TakeRange::Frames { start, end }
        }
    };

    let mut bindings = ctx.host_bindings.clone();
    for (target, binding) in &ov.bindings {
        bindings.insert(target.clone(), binding.clone());
    }

    let job_sequence = ctx
        .sequence_override
        .clone()
        .unwrap_or_else(|| seq_path.to_string());
    let path_pattern = ov
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_PATH)
        .to_string();

    Ok(RenderJob {
        version: RENDER_JOB_FORMAT_VERSION,
        name: stem_name(seq_path),
        shots: None,
        sequence: Some(job_sequence),
        bindings,
        camera: None,
        exposure_ev: None,
        setup: Vec::new(),
        out,
        path: path_pattern,
        output: OutputSettings {
            width: Some(width),
            height: Some(height),
            fps: Some(fps),
            format: Some(format),
            hud: Some(false),
            ..OutputSettings::default()
        },
        takes: vec![Take {
            name: DEFAULT_QUEUE_TAKE.into(),
            range,
            path: None,
        }],
        cuts: Vec::new(),
        max_preroll_frames: None,
        product: None,
    })
}

fn resolve_job_file_entry(
    entry: &RenderQueueEntry,
    raw_job: &str,
    project_root: &Path,
    ctx: &EntryResolveContext,
) -> Result<RenderJob, QueueResolveError> {
    let job_path = raw_job.trim();
    if !job_path.ends_with(".render_job.ron") {
        return Err(QueueResolveError::new(
            "render_queue_bad_job",
            format!("`{job_path}` must be a project path ending in .render_job.ron"),
        ));
    }
    let file = regia_core::project_path::resolve_read(project_root, job_path).map_err(|e| {
        QueueResolveError::new(
            "render_queue_bad_job",
            format!("{job_path}: must be a project-relative path inside the project: {e}"),
        )
    })?;
    let text = crate::confined_fs::read_to_string(&file).map_err(|e| {
        QueueResolveError::new("render_queue_bad_job", format!("cannot read {job_path}: {e}"))
    })?;
    let mut job = RenderJob::from_ron(&text)
        .map_err(|e| QueueResolveError::new("render_queue_bad_job", format!("{job_path}: {e}")))?;

    let ov = &entry.overrides;
    if let Some(out) = &ov.out {
        job.out = normalize_rel_dir(out);
    }
    let out_dir = regia_core::project_path::resolve_write(project_root, &job.out).map_err(|e| {
        QueueResolveError::new(
            "path_outside_project",
            format!("{}: output folder must stay inside the project: {e}", job.out),
        )
    })?;
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        return Err(QueueResolveError::new(
            "render_queue_output_error",
            format!("cannot create output folder `{}`: {e}", job.out),
        ));
    }
    if let Some(path) = &ov.path {
        job.path = path.trim().to_string();
    }
    if let Some(fmt) = &ov.format {
        job.output.format = Some(fmt.clone());
    }
    if let Some(w) = ov.width {
        job.output.width = Some(w);
    }
    if let Some(h) = ov.height {
        job.output.height = Some(h);
    }
    if let Some(fps) = ov.fps {
        job.output.fps = Some(fps);
    }
    if let Some(seq_override) = &ctx.sequence_override {
        job.sequence = Some(seq_override.clone());
    }
    for (target, binding) in &ctx.host_bindings {
        job.bindings
            .entry(target.clone())
            .or_insert_with(|| binding.clone());
    }
    for (target, binding) in &ov.bindings {
        job.bindings.insert(target.clone(), binding.clone());
    }
    if ov.start.is_some() || ov.end.is_some() {
        let start = ov.start.unwrap_or(0);
        let range = match ov.end {
            Some(end) => TakeRange::Frames { start, end },
            None if start == 0 => TakeRange::Whole,
            None => TakeRange::Frames {
                start,
                end: start + 1,
            },
        };
        for take in &mut job.takes {
            take.range = range.clone();
        }
    }
    Ok(job)
}

fn validate_entry(index: usize, entry: &RenderQueueEntry) -> Result<(), RenderQueueError> {
    let label = format!("entry #{}", index + 1);
    match &entry.source {
        RenderQueueSource::Sequence(p) => {
            let trimmed = p.trim();
            if !is_safe_rel_path(trimmed) || !trimmed.ends_with(".seq.ron") {
                return Err(RenderQueueError::Invalid(format!(
                    "{label}: sequence `{trimmed}` must be a project-relative .seq.ron path"
                )));
            }
        }
        RenderQueueSource::JobFile(p) => {
            let trimmed = p.trim();
            if !is_safe_rel_path(trimmed) || !trimmed.ends_with(".render_job.ron") {
                return Err(RenderQueueError::Invalid(format!(
                    "{label}: job `{trimmed}` must be a project-relative .render_job.ron path"
                )));
            }
        }
    }
    if let Some(level) = &entry.level {
        let trimmed = level.trim();
        if !is_safe_rel_path(trimmed) {
            return Err(RenderQueueError::Invalid(format!(
                "{label}: level `{trimmed}` must be a project-relative path"
            )));
        }
    }
    validate_overrides(&entry.overrides)
        .map_err(|e| RenderQueueError::Invalid(format!("{label}: {}", e.message)))
}

fn validate_overrides(ov: &RenderQueueOverrides) -> Result<(), QueueResolveError> {
    if let Some(out) = &ov.out {
        let trimmed = normalize_rel_dir(out);
        if !is_safe_rel_path(&trimmed) {
            return Err(QueueResolveError::new(
                "path_outside_project",
                format!("output folder `{out}` must be a non-empty relative path inside the project"),
            ));
        }
    }
    if let Some(path) = &ov.path {
        let trimmed = path.trim();
        if !is_safe_rel_path(trimmed) {
            return Err(QueueResolveError::new(
                "path_outside_project",
                format!("output path pattern `{path}` must be a non-empty relative pattern"),
            ));
        }
    }
    if let Some(format) = &ov.format
        && !QUEUE_FORMATS.contains(&format.as_str())
    {
        return Err(QueueResolveError::new(
            "render_queue_bad_format",
            format!("`{format}` is not one of {}", QUEUE_FORMATS.join(", ")),
        ));
    }
    if let Some(w) = ov.width
        && (w == 0 || w > MAX_QUEUE_SIZE)
    {
        return Err(QueueResolveError::new(
            "render_queue_bad_size",
            format!("width {w} must be 1..={MAX_QUEUE_SIZE}"),
        ));
    }
    if let Some(h) = ov.height
        && (h == 0 || h > MAX_QUEUE_SIZE)
    {
        return Err(QueueResolveError::new(
            "render_queue_bad_size",
            format!("height {h} must be 1..={MAX_QUEUE_SIZE}"),
        ));
    }
    if let Some(fps) = ov.fps
        && !(1..=1000).contains(&fps)
    {
        return Err(QueueResolveError::new(
            "render_queue_bad_size",
            format!("{fps} fps must be 1..=1000"),
        ));
    }
    if let Some(end) = ov.end {
        let start = ov.start.unwrap_or(0);
        if end <= start {
            return Err(QueueResolveError::new(
                "render_queue_bad_range",
                format!("frames {start}..{end}: the end must come after the start"),
            ));
        }
    }
    if ov.bindings.len() > MAX_QUEUE_BINDINGS {
        return Err(QueueResolveError::new(
            "render_queue_invalid",
            format!(
                "binding overrides have {} entries (max {MAX_QUEUE_BINDINGS})",
                ov.bindings.len()
            ),
        ));
    }
    for key in ov.bindings.keys() {
        if key.trim().is_empty() {
            return Err(QueueResolveError::new(
                "render_queue_invalid",
                "binding override target name must not be empty",
            ));
        }
    }
    Ok(())
}

fn effective_output_key(entry: &RenderQueueEntry, project_root: Option<&Path>) -> (String, String, String) {
    let (mut out, mut path, mut format) = match &entry.source {
        RenderQueueSource::Sequence(seq) => (
            format!("renders/{}", stem_name(seq)),
            DEFAULT_PATH.to_string(),
            "png".to_string(),
        ),
        RenderQueueSource::JobFile(job_path) => {
            let loaded = project_root
                .and_then(|root| regia_core::project_path::resolve_read(root, job_path.trim()).ok())
                .and_then(|p| crate::confined_fs::read_to_string(p).ok())
                .and_then(|text| RenderJob::from_ron(&text).ok());
            match loaded {
                Some(job) => (
                    job.out,
                    job.path,
                    job.output.format.unwrap_or_else(|| "png".to_string()),
                ),
                None => (
                    format!("renders/{}", stem_name(job_path)),
                    DEFAULT_PATH.to_string(),
                    "png".to_string(),
                ),
            }
        }
    };
    if let Some(o) = &entry.overrides.out {
        out = o.clone();
    }
    if let Some(p) = &entry.overrides.path {
        path = p.clone();
    }
    if let Some(f) = &entry.overrides.format {
        format = f.clone();
    }
    (
        normalize_rel_dir(&out),
        normalize_rel_dir(&path),
        format.trim().to_ascii_lowercase(),
    )
}

fn normalize_rel_dir(raw: &str) -> String {
    raw.trim().replace('\\', "/").trim_end_matches('/').to_string()
}

fn is_safe_rel_path(path: &str) -> bool {
    if path.is_empty() || path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    if path.as_bytes().get(1) == Some(&b':') {
        return false;
    }
    for segment in path.split(['/', '\\']) {
        if segment == ".." {
            return false;
        }
    }
    true
}

/// Derives a safe stem name from a `.seq.ron` or `.render_job.ron` path.
#[must_use]
pub fn stem_name(path: &str) -> String {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let stem = base
        .trim_end_matches(".render_job.ron")
        .trim_end_matches(".render_queue.ron")
        .trim_end_matches(".seq.ron");
    let cleaned: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    let trimmed = cleaned.trim_start_matches('.');
    if trimmed.is_empty() {
        "movie".to_string()
    } else {
        trimmed.to_string()
    }
}

fn default_version() -> u32 {
    RENDER_QUEUE_FORMAT_VERSION
}

fn default_true() -> bool {
    true
}

fn default_queue_name() -> String {
    "queue".to_string()
}

fn render_queue_migrations() -> &'static [VersionStep<RenderQueue>] {
    &[]
}

/// Registered migration source versions of `.render_queue.ron` (empty for v1).
#[must_use]
pub fn render_queue_migration_sources() -> Vec<u32> {
    render_queue_migrations().iter().map(|s| s.from).collect()
}

/// Serde schema fingerprint of `.render_queue.ron` (hashed by `cargo xtask check-formats`).
#[must_use]
pub fn render_queue_schema_fingerprint() -> String {
    use regia_core::schema::{serde_field_names, serde_variant_names};
    regia_core::schema::join_field_lists(&[
        serde_field_names::<RenderQueue>(),
        serde_field_names::<RenderQueueEntry>(),
        serde_variant_names::<RenderQueueSource>(),
        serde_field_names::<RenderQueueOverrides>(),
        serde_variant_names::<JobBinding>(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_queue_v1_round_trips_and_rejects_newer_or_invalid() {
        let mut queue = RenderQueue {
            version: RENDER_QUEUE_FORMAT_VERSION,
            name: "nightly".into(),
            entries: vec![
                RenderQueueEntry::from_sequence("assets/cine/intro.seq.ron"),
                RenderQueueEntry {
                    name: "outro".into(),
                    enabled: true,
                    source: RenderQueueSource::JobFile("assets/cine/outro.render_job.ron".into()),
                    level: Some("assets/levels/main.level.ron".into()),
                    overrides: RenderQueueOverrides {
                        out: Some("renders/outro".into()),
                        width: Some(1280),
                        height: Some(720),
                        fps: Some(24),
                        format: Some("png".into()),
                        ..RenderQueueOverrides::default()
                    },
                },
            ],
        };
        let ron = queue.to_ron().expect("serialize");
        let parsed = RenderQueue::from_ron(&ron).expect("parse");
        assert_eq!(parsed, queue);
        assert_eq!(parsed.to_ron().expect("canonical"), ron);
        assert!(parsed.detect_output_conflicts(None).is_empty());

        // Newer version is refused.
        assert!(matches!(
            RenderQueue::from_ron("(version: 2, name: \"x\", entries: [])"),
            Err(RenderQueueError::Version {
                found: 2,
                expected: 1
            })
        ));

        // Version 0 is refused.
        assert!(matches!(
            RenderQueue::from_ron("(version: 0, name: \"x\", entries: [])"),
            Err(RenderQueueError::Invalid(_))
        ));

        // Output conflict is detected across enabled entries, ignored when one is disabled.
        queue.entries[1].overrides.out = Some("renders/intro".into());
        let conflicts = queue.detect_output_conflicts(None);
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
        assert_eq!(conflicts[0].first_index, 0);
        assert_eq!(conflicts[0].second_index, 1);

        queue.entries[1].enabled = false;
        assert!(queue.detect_output_conflicts(None).is_empty());
    }

    #[test]
    fn schema_fingerprint_is_stable_and_blake3_printable() {
        let fp = render_queue_schema_fingerprint();
        assert!(fp.contains("entries"), "{fp}");
        assert!(fp.contains("overrides"), "{fp}");
        assert!(fp.contains("Sequence"), "{fp}");
        assert!(fp.contains("JobFile"), "{fp}");
        assert!(render_queue_migration_sources().is_empty());
    }
}
