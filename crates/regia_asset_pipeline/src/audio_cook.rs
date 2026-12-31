// SPDX-License-Identifier: MPL-2.0
//! The audio importer: loudness at import (`docs/specs/95-loudness-importers.md` § 2, ADR-1855).
//!
//! A `.wav`, `.ogg`, `.flac` or `.mp3` source is decoded with the runtime decoder and measured
//! (ITU-R BS.1770-4 / EBU R128, `regia_audio::SoundLoudness`). The cooked output is the record
//! together with the source file's bytes (type `regia_audio::CookedSound`,
//! `regia_audio::cooked_sound`, ADR-2788), so a pak carries each sound and its gain in one entry and a
//! packaged game plays it with no loose file; the source file on disk is not changed, and a loose
//! file still loads as before. After every cook the records are gathered into
//! `<cooked cache>/loudness.ron` ([`write_loudness_table`]), which a host hands to
//! `SoundAssets::set_loudness_normalization`.
//!
//! Policy: `<project>/loudness.toml` (`target_lufs`, `true_peak_ceiling_db`; optional), and per
//! sound the `.meta` `settings` string ([`AudioImporterSettings`]).
//!
//! Two more rows (ADR-2721): a sound whose settings say `impulse_response: Some(true)` is also
//! checked as a convolution impulse response (it must decode whole, fit the desktop tier's 4 s,
//! and is never loudness-normalized, which would change the room's level), and an
//! `.ambience.ron` is validated ([`cook_ambience`]) and cooked as its own text.

use std::collections::BTreeMap;
use std::path::Path;

use regia_asset::{AssetId, decode_cooked_file};
use regia_audio::{LOUDNESS_TABLE_FILE, LoudnessPolicy, LoudnessTable, SoundLoudness};
use serde::{Deserialize, Serialize};

use crate::cook::CookError;
use crate::db::AssetDatabase;

/// The project's loudness policy file, at the project root.
pub const LOUDNESS_CONFIG_FILE: &str = "loudness.toml";

/// The importer name the cook records for sounds.
pub const AUDIO_IMPORTER: &str = "audio";

/// The cooked type path of a sound's loudness record alone (written before ADR-2788; read, never written).
pub const SOUND_LOUDNESS_TYPE: &str = "regia_audio::SoundLoudness";

/// The cooked type path of a sound: its source bytes and loudness record (ADR-2788).
pub const COOKED_SOUND_TYPE: &str = regia_audio::cooked_sound::COOKED_SOUND_TYPE;

/// True for the source extensions the audio importer reads (lowercase, no dot).
#[must_use]
pub fn is_audio_extension(ext: &str) -> bool {
    matches!(ext, "wav" | "ogg" | "flac" | "mp3")
}

/// Delivery class for one sound (ADR-8548). Omitted means the engine Sfx class.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoundDeliveryClass {
    /// Short effects. Default when a sound names no class.
    #[default]
    Sfx,
    /// Speech.
    Dialogue,
    /// Music beds and stingers.
    Music,
    /// Long ambience.
    Ambience,
    /// Interface clicks.
    Ui,
    /// Convolution impulse response. Never loudness-normalized.
    Impulse,
}

impl SoundDeliveryClass {
    /// Stable snake-case name (`sfx`, `dialogue`, `music`, `ambience`, `ui`, `impulse`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sfx => "sfx",
            Self::Dialogue => "dialogue",
            Self::Music => "music",
            Self::Ambience => "ambience",
            Self::Ui => "ui",
            Self::Impulse => "impulse",
        }
    }

    /// Parses [`Self::as_str`]. Unknown text is `None`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "sfx" => Self::Sfx,
            "dialogue" => Self::Dialogue,
            "music" => Self::Music,
            "ambience" => Self::Ambience,
            "ui" => Self::Ui,
            "impulse" => Self::Impulse,
            _ => return None,
        })
    }

    /// Engine thresholds for this class. A 48 kHz tone inside a few seconds fits every class.
    #[must_use]
    pub const fn budget(self) -> ClassBudget {
        match self {
            Self::Sfx => ClassBudget::new(8_000, 96_000, 30.0, 32_u64 << 20, true),
            Self::Dialogue => ClassBudget::new(16_000, 48_000, 180.0, 64_u64 << 20, true),
            Self::Music => ClassBudget::new(44_100, 96_000, 15.0 * 60.0, 256_u64 << 20, true),
            Self::Ambience => ClassBudget::new(22_050, 96_000, 10.0 * 60.0, 128_u64 << 20, true),
            Self::Ui => ClassBudget::new(22_050, 48_000, 8.0, 8_u64 << 20, true),
            Self::Impulse => ClassBudget::new(44_100, 48_000, 4.0, 8_u64 << 20, false),
        }
    }
}

/// Engine or overlaid class thresholds. Channel count is the source count the decoder reports
/// (1 when every frame is dual-mono, otherwise 2).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ClassBudget {
    /// Lowest accepted sample rate, Hz.
    pub min_hz: u32,
    /// Highest accepted sample rate, Hz.
    pub max_hz: u32,
    /// Highest source channel count.
    pub max_channels: u32,
    /// Longest clip before a duration warning, seconds. This does not tighten the decode cap.
    pub max_secs: f64,
    /// Decode-byte cap. Past this, measurement stops with a decode-limit error and stores nothing.
    pub max_decoded_bytes: u64,
    /// Whether the class normalizes when the asset does not say.
    pub normalize: bool,
}

impl ClassBudget {
    const fn new(min_hz: u32, max_hz: u32, max_secs: f64, max_decoded_bytes: u64, normalize: bool) -> Self {
        Self {
            min_hz,
            max_hz,
            max_channels: 2,
            max_secs,
            max_decoded_bytes,
            normalize,
        }
    }

    /// Applies a project overlay. Unset overlay fields keep these values.
    #[must_use]
    pub fn overlay(self, over: ClassThresholdOverride) -> Self {
        Self {
            min_hz: over.min_sample_rate.unwrap_or(self.min_hz),
            max_hz: over.max_sample_rate.unwrap_or(self.max_hz),
            max_channels: over.max_channels.unwrap_or(self.max_channels),
            max_secs: over.max_duration_secs.unwrap_or(self.max_secs),
            max_decoded_bytes: over.max_decoded_bytes.unwrap_or(self.max_decoded_bytes),
            normalize: over.normalize.unwrap_or(self.normalize),
        }
    }
}

/// Optional per-class numbers in `loudness.toml` (`[classes.sfx]`). Unknown keys are refused.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ClassThresholdOverride {
    /// Lowest sample rate, Hz.
    pub min_sample_rate: Option<u32>,
    /// Highest sample rate, Hz.
    pub max_sample_rate: Option<u32>,
    /// Highest source channel count.
    pub max_channels: Option<u32>,
    /// Longest clip, seconds, before a duration warning.
    pub max_duration_secs: Option<f64>,
    /// Decode-byte cap. `0` refuses every frame.
    pub max_decoded_bytes: Option<u64>,
    /// Replaces the class normalize default.
    pub normalize: Option<bool>,
}

impl ClassThresholdOverride {
    /// `None` when every set field is usable. A zero byte cap is usable: it is a hard decode stop.
    #[must_use]
    pub fn problem(self) -> Option<&'static str> {
        if let Some(secs) = self.max_duration_secs
            && !(secs.is_finite() && secs >= 0.0)
        {
            return Some("max_duration_secs is not a finite duration");
        }
        if self.min_sample_rate == Some(0) {
            return Some("min_sample_rate is 0");
        }
        if self.max_sample_rate == Some(0) {
            return Some("max_sample_rate is 0");
        }
        if let (Some(lo), Some(hi)) = (self.min_sample_rate, self.max_sample_rate)
            && lo > hi
        {
            return Some("min_sample_rate is above max_sample_rate");
        }
        if self.max_channels == Some(0) {
            return Some("max_channels is 0");
        }
        None
    }

    /// Whether any field is set.
    #[must_use]
    pub fn is_override(self) -> bool {
        self.min_sample_rate.is_some()
            || self.max_sample_rate.is_some()
            || self.max_channels.is_some()
            || self.max_duration_secs.is_some()
            || self.max_decoded_bytes.is_some()
            || self.normalize.is_some()
    }
}

/// Per-sound audio importer settings: the `.meta` `settings` string, RON.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioImporterSettings {
    /// `Some(false)` excludes this sound from normalization (a pre-mastered stem). Default on.
    pub normalize: Option<bool>,
    /// Replaces the project's target loudness for this sound, LUFS.
    pub target_lufs: Option<f32>,
    /// Overrides the project's ship mode for this sound (`audio_cook.toml`; RON `Some(vorbis)`).
    pub mode: Option<crate::audio_transcode::AudioCookMode>,
    /// Vorbis quality on desktop for this sound, replacing the project's.
    pub quality: Option<f32>,
    /// Vorbis quality on Android for this sound, replacing the project's.
    pub android_quality: Option<f32>,
    /// Overrides the project's `force` (transcode an `.ogg` or `.mp3` source too).
    pub force: Option<bool>,
    /// `Some(true)`: the sound is a convolution impulse response (checked as one, never
    /// normalized; ADR-2721).
    pub impulse_response: Option<bool>,
    /// Delivery class. `Some(impulse)` is also an impulse response.
    pub class: Option<SoundDeliveryClass>,
    /// Loop start, seconds. Absent with [`Self::loop_end_secs`] means the sound does not loop.
    pub loop_start_secs: Option<f64>,
    /// Loop end, seconds.
    pub loop_end_secs: Option<f64>,
}

impl AudioImporterSettings {
    /// Parses the `.meta` settings string; an empty string is the defaults. A malformed string,
    /// or a target outside `LoudnessPolicy::TARGET_RANGE`, gives the defaults and the problem.
    #[must_use]
    pub fn from_meta_string(settings: Option<&str>) -> (Self, Option<String>) {
        let Some(text) = settings.filter(|s| !s.trim().is_empty()) else {
            return (Self::default(), None);
        };
        match ron::from_str::<Self>(text) {
            Ok(parsed) => {
                let (lo, hi) = LoudnessPolicy::TARGET_RANGE;
                if let Some(q) = [parsed.quality, parsed.android_quality]
                    .into_iter()
                    .flatten()
                    .find(|q| !crate::audio_transcode::quality_ok(*q))
                {
                    return (
                        Self::default(),
                        Some(invalid_policy_message(format!(
                            "audio settings: quality {q} is outside the Vorbis range"
                        ))),
                    );
                }
                if let Some(t) = parsed.target_lufs
                    && !(t.is_finite() && (lo..=hi).contains(&t))
                {
                    return (
                        Self::default(),
                        Some(invalid_policy_message(format!(
                            "audio settings: target_lufs {t} is outside {lo}..={hi}"
                        ))),
                    );
                }
                if let Some(bound) = [parsed.loop_start_secs, parsed.loop_end_secs]
                    .into_iter()
                    .flatten()
                    .find(|bound| !bound.is_finite())
                {
                    return (
                        Self::default(),
                        Some(invalid_policy_message(format!(
                            "audio settings: loop bound {bound} is not finite"
                        ))),
                    );
                }
                (parsed, None)
            }
            Err(e) => (
                Self::default(),
                Some(invalid_policy_message(format!(
                    "audio settings are not valid RON: {e}"
                ))),
            ),
        }
    }

    /// Whether normalization applies (default on; never for an impulse response).
    #[must_use]
    pub fn normalize(&self) -> bool {
        self.normalize.unwrap_or(true) && !self.is_impulse_response()
    }

    /// Whether the sound is a convolution impulse response.
    #[must_use]
    pub fn is_impulse_response(&self) -> bool {
        self.impulse_response.unwrap_or(false) || self.class == Some(SoundDeliveryClass::Impulse)
    }

    /// Drops both loop bounds. Other fields stay.
    #[must_use]
    pub fn without_loop(mut self) -> Self {
        self.loop_start_secs = None;
        self.loop_end_secs = None;
        self
    }

    /// Partial settings RON containing only `Some` fields. An all-default value is
    /// `(normalize: Some(true))`, which the import-settings form accepts.
    #[must_use]
    pub fn to_partial_ron(&self) -> String {
        let mut parts = Vec::new();
        if let Some(value) = self.normalize {
            parts.push(format!("normalize: Some({value})"));
        }
        if let Some(value) = self.target_lufs {
            parts.push(format!("target_lufs: Some({value})"));
        }
        if let Some(value) = self.mode {
            let token = match value {
                crate::audio_transcode::AudioCookMode::Keep => "keep",
                crate::audio_transcode::AudioCookMode::Vorbis => "vorbis",
            };
            parts.push(format!("mode: Some({token})"));
        }
        if let Some(value) = self.quality {
            parts.push(format!("quality: Some({value})"));
        }
        if let Some(value) = self.android_quality {
            parts.push(format!("android_quality: Some({value})"));
        }
        if let Some(value) = self.force {
            parts.push(format!("force: Some({value})"));
        }
        if let Some(value) = self.impulse_response {
            parts.push(format!("impulse_response: Some({value})"));
        }
        if let Some(class) = self.class {
            parts.push(format!("class: Some({})", class.as_str()));
        }
        if let Some(value) = self.loop_start_secs {
            parts.push(format!("loop_start_secs: Some({value})"));
        }
        if let Some(value) = self.loop_end_secs {
            parts.push(format!("loop_end_secs: Some({value})"));
        }
        if parts.is_empty() {
            "(normalize: Some(true))".to_string()
        } else {
            format!("({})", parts.join(", "))
        }
    }
}

/// Why `loudness.toml` did or did not contribute a policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum PolicySource {
    /// No `loudness.toml`. Engine defaults apply and there is no problem.
    Missing,
    /// The file parsed and every class table was usable.
    Parsed,
    /// The file exists and was refused. Cook still uses the engine defaults.
    Rejected {
        /// The `audio_invalid_policy` message.
        problem: String,
    },
}

/// `loudness.toml`: the loudness policy plus optional delivery classes (ADR-8548).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AudioDeliveryFile {
    /// Policy the cook applies. Engine defaults when the file is missing or rejected.
    pub policy: LoudnessPolicy,
    /// How the file was read.
    pub source: PolicySource,
    /// The file set `target_lufs`.
    pub target_from_file: bool,
    /// The file set `true_peak_ceiling_db`.
    pub ceiling_from_file: bool,
    /// `default_class`, when it parsed.
    pub default_class: Option<SoundDeliveryClass>,
    /// Per-class overlays. Empty when the file was rejected.
    pub classes: BTreeMap<SoundDeliveryClass, ClassThresholdOverride>,
}

impl AudioDeliveryFile {
    fn missing() -> Self {
        Self {
            policy: LoudnessPolicy::default(),
            source: PolicySource::Missing,
            target_from_file: false,
            ceiling_from_file: false,
            default_class: None,
            classes: BTreeMap::new(),
        }
    }

    fn rejected(problem: String) -> Self {
        Self {
            policy: LoudnessPolicy::default(),
            source: PolicySource::Rejected { problem },
            target_from_file: false,
            ceiling_from_file: false,
            default_class: None,
            classes: BTreeMap::new(),
        }
    }

    /// Whether a `loudness.toml` was found.
    #[must_use]
    pub fn present(&self) -> bool {
        !matches!(self.source, PolicySource::Missing)
    }

    /// Whether the file's policy and class tables are usable. A missing file is accepted.
    #[must_use]
    pub fn accepted(&self) -> bool {
        !matches!(self.source, PolicySource::Rejected { .. })
    }

    /// The refusal, when [`Self::accepted`] is false.
    #[must_use]
    pub fn problem(&self) -> Option<&str> {
        match &self.source {
            PolicySource::Rejected { problem } => Some(problem),
            PolicySource::Missing | PolicySource::Parsed => None,
        }
    }
}

/// `loudness.toml`'s shape. Class tables are optional; unknown keys are still refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DeliveryConfigFile {
    target_lufs: Option<f32>,
    true_peak_ceiling_db: Option<f32>,
    default_class: Option<String>,
    #[serde(default)]
    classes: BTreeMap<String, ClassThresholdOverride>,
}

fn invalid_policy_message(detail: impl std::fmt::Display) -> String {
    format!("audio_invalid_policy: {detail}")
}

/// The project's loudness file, including class tables. A missing file is the engine defaults.
#[must_use]
pub fn load_delivery_file(project_root: &Path) -> AudioDeliveryFile {
    let path = project_root.join(LOUDNESS_CONFIG_FILE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return AudioDeliveryFile::missing();
    };
    match parse_delivery_text(&text) {
        Ok(file) => file,
        Err(problem) => AudioDeliveryFile::rejected(problem),
    }
}

fn parse_delivery_text(text: &str) -> Result<AudioDeliveryFile, String> {
    let file: DeliveryConfigFile = toml::from_str(text).map_err(|error| {
        invalid_policy_message(format!("{LOUDNESS_CONFIG_FILE}: {error}; using the defaults"))
    })?;
    let defaults = LoudnessPolicy::default();
    let policy = LoudnessPolicy {
        target_lufs: file.target_lufs.unwrap_or(defaults.target_lufs),
        true_peak_ceiling_db: file.true_peak_ceiling_db.unwrap_or(defaults.true_peak_ceiling_db),
    };
    if let Some(problem) = policy.problem() {
        return Err(invalid_policy_message(format!(
            "{LOUDNESS_CONFIG_FILE}: {problem}; using the defaults"
        )));
    }
    let default_class = match file.default_class.as_deref() {
        None => None,
        Some(name) => Some(SoundDeliveryClass::parse(name).ok_or_else(|| {
            invalid_policy_message(format!(
                "{LOUDNESS_CONFIG_FILE}: unknown default_class `{name}`; using the defaults"
            ))
        })?),
    };
    let mut classes = BTreeMap::new();
    for (name, over) in file.classes {
        let class = SoundDeliveryClass::parse(&name).ok_or_else(|| {
            invalid_policy_message(format!(
                "{LOUDNESS_CONFIG_FILE}: unknown class `{name}`; using the defaults"
            ))
        })?;
        if let Some(problem) = over.problem() {
            return Err(invalid_policy_message(format!(
                "{LOUDNESS_CONFIG_FILE}: class `{name}`: {problem}; using the defaults"
            )));
        }
        classes.insert(class, over);
    }
    Ok(AudioDeliveryFile {
        policy,
        source: PolicySource::Parsed,
        target_from_file: file.target_lufs.is_some(),
        ceiling_from_file: file.true_peak_ceiling_db.is_some(),
        default_class,
        classes,
    })
}

/// `None` when `text` is an accepted `loudness.toml`. Otherwise the `audio_invalid_policy` message.
///
/// A project-scope apply writes the file only when this returns `None`.
#[must_use]
pub fn delivery_text_problem(text: &str) -> Option<String> {
    parse_delivery_text(text).err()
}

/// Engine-default `loudness.toml`. The text parses as an accepted policy.
#[must_use]
pub fn default_delivery_toml() -> String {
    let policy = LoudnessPolicy::default();
    format!(
        "target_lufs = {}\ntrue_peak_ceiling_db = {}\n",
        policy.target_lufs, policy.true_peak_ceiling_db
    )
}

/// The project's policy from `<project>/loudness.toml`, and its problem (malformed, unknown key,
/// out of range; the defaults then apply). No file is the defaults and no problem.
#[must_use]
pub fn load_loudness_policy(project_root: &Path) -> (LoudnessPolicy, Option<String>) {
    let file = load_delivery_file(project_root);
    (file.policy, file.problem().map(str::to_string))
}

/// Class and loop identity appended to the cook key. Empty for a sound that sets neither.
fn cache_suffix(settings: &AudioImporterSettings) -> String {
    let mut extra = String::new();
    if let Some(class) = settings.class {
        extra.push_str(";class=");
        extra.push_str(class.as_str());
    }
    if let Some(start) = settings.loop_start_secs {
        extra.push_str(&format!(";loop_start={start:?}"));
    }
    if let Some(end) = settings.loop_end_secs {
        extra.push_str(&format!(";loop_end={end:?}"));
    }
    extra
}

/// The cook's output for one sound: importer, settings hash, id, type path, payload.
pub(crate) struct AudioCook {
    pub(crate) settings_hash: [u8; 32],
    pub(crate) id: AssetId,
    pub(crate) payload: Vec<u8>,
}

/// Decodes and measures one sound source, applying the project policy and its `.meta` settings.
/// The loudness is measured on the **source** whatever the ship plan; a transcode plan also
/// encodes the sound into the cooked cache (`audio_transcode`, ADR-3230), so a corrupt source
/// fails here with the same error as before.
pub(crate) fn cook_audio(
    source: &Path,
    bytes: &[u8],
    ext: &str,
    project_root: &Path,
    rel_path: &str,
    cache_dir: &Path,
    platform: &str,
) -> Result<AudioCook, CookError> {
    let _span =
        tracing::info_span!(target: "regia_asset_pipeline", "cook_audio", path = %source.display()).entered();
    let meta = AssetDatabase::load_or_create_meta(source, AUDIO_IMPORTER).map_err(CookError::Db)?;
    let resolved = crate::import_rules::resolve_for_cook(
        project_root,
        rel_path,
        AUDIO_IMPORTER,
        meta.settings.as_deref(),
    );
    let (settings, problem) =
        AudioImporterSettings::from_meta_string((!resolved.is_empty()).then_some(resolved.as_ref()));
    if let Some(problem) = problem {
        tracing::warn!(target: "regia_asset_pipeline", path = %source.display(), "{problem}");
        // Spec 95 § 2.2: a malformed settings string is a cook warning (the cook report drains
        // this queue after each source), not only a log line; the defaults apply.
        crate::subasset_remap::push_warnings([format!("{rel_path}: {problem}; using the defaults")]);
    }
    let (policy, policy_problem) = load_loudness_policy(project_root);
    if let Some(problem) = policy_problem {
        tracing::warn!(target: "regia_asset_pipeline", "{problem}");
    }
    let (ship_policy, ship_problem) = crate::audio_transcode::load_audio_cook_policy(project_root);
    if let Some(problem) = ship_problem {
        tracing::warn!(target: "regia_asset_pipeline", "{problem}");
    }
    let plan = crate::audio_transcode::resolve_plan(&ship_policy, &settings, ext, platform);
    if settings.is_impulse_response() {
        check_impulse_response(bytes)?;
    }
    let label = source.display().to_string();
    let mut record = regia_audio::measure_sound_bytes(bytes.to_vec(), &label)
        .map_err(|e| CookError::Audio(format!("{ext}: {e}")))?;
    record.apply_policy(&policy, settings.normalize(), settings.target_lufs);
    crate::audio_transcode::transcode_cached(cache_dir, rel_path, bytes, plan)
        .map_err(|e| CookError::Audio(format!("{ext}: {e}")))?;
    let settings_hash = *blake3::hash(
        format!(
            "audio2;normalize={:?};target={:?};policy={:?},{:?}{}{}{}",
            settings.normalize,
            settings.target_lufs,
            policy.target_lufs,
            policy.true_peak_ceiling_db,
            plan.key_text(),
            // Empty unless a class or loop is set, so a default sound keeps its cache entry.
            cache_suffix(&settings),
            // Only an IR adds to the key, so every other sound keeps its cache entry.
            if settings.is_impulse_response() { ";ir" } else { "" }
        )
        .as_bytes(),
    )
    .as_bytes();
    let payload = regia_audio::cooked_sound::CookedSound {
        loudness: record,
        data: bytes.to_vec(),
    }
    .to_bytes()
    .map_err(|e| CookError::Audio(format!("{ext}: {e}")))?;
    Ok(AudioCook {
        settings_hash,
        id: meta.id,
        payload,
    })
}

/// Checks a sound marked as an impulse response: it decodes whole (a cut WAV is refused), is not
/// silent or non-finite, and fits the desktop tier at 48 kHz. The header's frame count is checked
/// against the tier before the decode, so a file that declares too many frames is refused
/// without decoding it, and a file that declares none stops decoding at the cap. The error starts with the `regia_audio::ConvolutionError::code`.
///
/// # Errors
/// [`CookError::Audio`] naming the refusal.
pub fn check_impulse_response(bytes: &[u8]) -> Result<(), CookError> {
    // A header the probe cannot read falls through to the decode, which names the problem.
    if let Ok(header) = regia_audio::probe_sound_header(bytes, "impulse response")
        && let Some(frames) = header.frames
    {
        let tier = regia_audio::ConvolutionTier::Desktop;
        let cap = tier.max_ir_frames(48_000);
        // The length `ConvolutionKernel::prepare` resamples to: ceil(frames * 48000 / rate).
        let at_check_rate = (frames as f64 * 48_000.0 / f64::from(header.sample_rate)).ceil();
        if at_check_rate > cap as f64 {
            let e = regia_audio::ConvolutionError::TooLong {
                frames: at_check_rate as usize,
                cap,
                tier: tier.name(),
            };
            return Err(CookError::Audio(format!("{}: {e}", e.code())));
        }
    }
    // A file whose header states no length (FLAC, Ogg) stops decoding at the tier cap
    // (KI-AU-027) instead of being decoded whole before the check.
    let ir = regia_audio::ImpulseResponse::from_encoded_bytes_for_tier(
        bytes,
        regia_audio::ConvolutionTier::Desktop,
        48_000,
    )
    .map_err(|e| CookError::Audio(format!("{}: {e}", e.code())))?;
    regia_audio::ConvolutionKernel::prepare(&ir, 48_000, regia_audio::ConvolutionTier::Desktop)
        .map_err(|e| CookError::Audio(format!("{}: {e}", e.code())))?;
    Ok(())
}

/// The importer name the cook records for `.ambience.ron` files.
pub const AMBIENCE_IMPORTER: &str = "ambience";

/// The cooked type path of an ambience file (its validated RON text).
pub const AMBIENCE_TYPE: &str = "regia_audio::AmbienceDef";

/// True for an `.ambience.ron` source.
#[must_use]
pub fn is_ambience(source: &Path) -> bool {
    source
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| crate::cook::name_ends_with(n, ".ambience.ron"))
}

/// Validates an `.ambience.ron` (`regia_audio::AmbienceDef::from_ron`) and cooks it as its text:
/// `(id, settings hash, payload)`. A file that does not load fails the cook with the
/// `ambience_*` code, so a broken ambience never ships.
///
/// # Errors
/// [`CookError::Audio`] with the `ambience_*` code; a `.meta` error.
pub fn cook_ambience(source: &Path, bytes: &[u8]) -> Result<(AssetId, [u8; 32], Vec<u8>), CookError> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| CookError::Audio(format!("ambience_parse: {}: not UTF-8 text", source.display())))?;
    regia_audio::AmbienceDef::from_ron(text)
        .map_err(|e| CookError::Audio(format!("{}: {}: {e}", e.code(), source.display())))?;
    let meta = AssetDatabase::load_or_create_meta(source, AMBIENCE_IMPORTER).map_err(CookError::Db)?;
    Ok((meta.id, *blake3::hash(bytes).as_bytes(), bytes.to_vec()))
}

/// Gathers every cooked sound's record into `<cache_dir>/loudness.ron` (written atomically), with
/// the project's policy. Sources no longer on disk are left out. Nothing is written when the
/// project has no sounds and no table yet. Returns the number of entries and the problems met
/// (an unreadable record is left out of the table and named).
///
/// # Errors
///
/// The table could not be serialized or written.
pub fn write_loudness_table(
    project_root: &Path,
    cache_dir: &Path,
    db: &AssetDatabase,
) -> Result<(usize, Vec<String>), String> {
    let _span = tracing::debug_span!(target: "regia_asset_pipeline", "write_loudness_table").entered();
    let (policy, problem) = load_loudness_policy(project_root);
    let mut problems: Vec<String> = problem.into_iter().collect();
    let mut table = LoudnessTable {
        policy,
        ..LoudnessTable::default()
    };
    for (rel_path, entry) in &db.entries {
        if entry.importer != AUDIO_IMPORTER || !project_root.join(rel_path).is_file() {
            continue;
        }
        match read_record(&regia_asset::cook_set::resolve(
            &cache_dir.join(&entry.cooked_rel),
        )) {
            Ok(record) => {
                table.entries.insert(rel_path.clone(), record);
            }
            Err(e) => problems.push(format!("loudness table: {rel_path}: {e}")),
        }
    }
    let path = cache_dir.join(LOUDNESS_TABLE_FILE);
    if table.entries.is_empty() && !regia_asset::cook_set::is_file(&path) {
        return Ok((0, problems));
    }
    let text = table.to_ron_string().map_err(|e| e.to_string())?;
    crate::cook_ledger::write_atomic(&path, text.as_bytes()).map_err(|e| e.to_string())?;
    Ok((table.entries.len(), problems))
}

/// Stages the cook's loudness table into a package (ADR-4898): `<cooked cache>/loudness.ron` of
/// `platform` is checked and written to `<assets_dir>/loudness.ron`, next to the sounds it names, so
/// a packaged game loads it with `LoudnessTable::load` (or `audio.set_loudness_normalization` with
/// `table: "assets/loudness.ron"`); the table's `assets/...` keys match the shipped files by path
/// suffix. Returns the staged path, or `None` when the cook wrote no table (no sounds). The write
/// is atomic (temporary file, then rename); nothing is created on an error.
///
/// # Errors
///
/// The message starts with its code: `loudness_table_invalid` (the cooked table does not read),
/// `loudness_table_conflict` (a file is already staged at that path, such as a raw
/// `assets/loudness.ron` of the project) or `loudness_table_write` (the staged file could not be
/// written).
pub fn stage_loudness_table(
    project_root: &Path,
    platform: &str,
    assets_dir: &Path,
) -> Result<Option<std::path::PathBuf>, String> {
    let _span = tracing::debug_span!(target: "regia_asset_pipeline", "stage_loudness_table").entered();
    let cooked = regia_asset::cooked_cache_dir(project_root, platform).join(LOUDNESS_TABLE_FILE);
    let bytes = match regia_asset::cook_set::read(&cooked) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("loudness_table_invalid: {}: {e}", cooked.display())),
    };
    let table = LoudnessTable::from_ron(&bytes)
        .map_err(|e| format!("loudness_table_invalid: {}: {e}", cooked.display()))?;
    if table.entries.is_empty() {
        return Ok(None);
    }
    let out = assets_dir.join(LOUDNESS_TABLE_FILE);
    let conflict = || {
        format!(
            "loudness_table_conflict: {} is already staged (a raw asset may not use the loudness table's name)",
            out.display()
        )
    };
    if out.exists() {
        return Err(conflict());
    }
    std::fs::create_dir_all(assets_dir)
        .map_err(|e| format!("loudness_table_write: {}: {e}", assets_dir.display()))?;
    match crate::cook_ledger::write_new_atomic(&out, &bytes) {
        Ok(true) => Ok(Some(out)),
        Ok(false) => Err(conflict()),
        Err(e) => Err(format!("loudness_table_write: {}: {e}", out.display())),
    }
}

fn read_record(path: &Path) -> Result<SoundLoudness, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let (header, payload) = decode_cooked_file(&bytes).map_err(|e| e.to_string())?;
    if header.type_tag == regia_core::id::TypePathHash::of(SOUND_LOUDNESS_TYPE) {
        return postcard::from_bytes(payload).map_err(|e| e.to_string());
    }
    regia_audio::cooked_sound::CookedSound::from_bytes(payload)
        .map(|sound| sound.loudness)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 16-bit mono WAV of `samples` at 48 kHz.
    fn wav(samples: &[f32]) -> Vec<u8> {
        let data_len = (samples.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&48_000u32.to_le_bytes());
        out.extend_from_slice(&96_000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&((s * 30_000.0) as i16).to_le_bytes());
        }
        out
    }

    #[test]
    fn impulse_responses_are_checked_and_never_normalized() {
        let (s, p) = AudioImporterSettings::from_meta_string(Some("(impulse_response: Some(true))"));
        assert!(p.is_none() && s.is_impulse_response() && !s.normalize());
        let ir: Vec<f32> = (0..2_400)
            .map(|i| 0.8 * (-(i as f32) / 300.0).exp() * if i % 2 == 0 { 1.0 } else { -1.0 })
            .collect();
        let good = wav(&ir);
        check_impulse_response(&good).expect("a decaying IR passes");
        let cut = check_impulse_response(&good[..good.len() - 100]).expect_err("cut");
        assert!(cut.to_string().contains("ir_truncated"), "{cut}");
        let silent = check_impulse_response(&wav(&[0.0; 64])).expect_err("silent");
        assert!(silent.to_string().contains("ir_silent"), "{silent}");
        let long = check_impulse_response(&wav(&vec![0.1; 48_000 * 5])).expect_err("5 s");
        assert!(long.to_string().contains("ir_too_long"), "{long}");
    }

    /// A 16-bit mono WAV at `rate` whose header declares `declared_frames` frames, followed by
    /// only the `present` samples.
    fn wav_declaring(rate: u32, declared_frames: u32, present: &[f32]) -> Vec<u8> {
        let data_len = declared_frames * 2;
        let mut out = wav(&[]);
        out[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
        out[24..28].copy_from_slice(&rate.to_le_bytes());
        out[28..32].copy_from_slice(&(rate * 2).to_le_bytes());
        out[40..44].copy_from_slice(&data_len.to_le_bytes());
        for s in present {
            out.extend_from_slice(&((s * 30_000.0) as i16).to_le_bytes());
        }
        out
    }

    /// An IR is not decoded whole before the tier check: the header's frame count is checked
    /// against the desktop tier first, so a file that
    /// declares 10 minutes is refused as `ir_too_long` from its header (its 1 s of data is never
    /// decoded; the decode would have refused it as `ir_truncated`).
    #[test]
    fn an_impulse_response_is_checked_against_the_tier_from_its_header() {
        let second: Vec<f32> = (0..48_000).map(|i| 0.5 * (-(i as f32) / 4_000.0).exp()).collect();
        let ten_minutes = check_impulse_response(&wav_declaring(48_000, 48_000 * 600, &second))
            .expect_err("10 minutes is past every tier");
        let text = ten_minutes.to_string();
        assert!(
            text.contains("ir_too_long"),
            "the header check refuses first: {text}"
        );
        assert!(
            text.contains("28800000"),
            "the header's frame count is named: {text}"
        );
        // At 96 kHz the header's frames are counted at the 48 kHz check rate: 5 s (480 000
        // frames, 240 000 at 48 kHz) is past the 4 s desktop cap.
        let fast = check_impulse_response(&wav_declaring(96_000, 96_000 * 5, &second[..9_600]))
            .expect_err("5 s at 96 kHz");
        assert!(fast.to_string().contains("ir_too_long"), "{fast}");
        assert!(fast.to_string().contains("240000"), "{fast}");
        // A header within the cap still decodes (and the cut is still caught by the decode).
        let cut = check_impulse_response(&wav_declaring(48_000, 48_000 * 2, &second))
            .expect_err("2 s declared, 1 s present");
        assert!(cut.to_string().contains("ir_truncated"), "{cut}");
    }

    /// A mono 16-bit 48 kHz FLAC whose STREAMINFO states no length (total samples 0), made of
    /// `blocks` constant frames of 4096 samples at `value`.
    fn flac_unsized(blocks: u32, value: i16) -> Vec<u8> {
        fn crc8(bytes: &[u8]) -> u8 {
            bytes.iter().fold(0u8, |mut crc, b| {
                crc ^= b;
                for _ in 0..8 {
                    crc = if crc & 0x80 != 0 {
                        (crc << 1) ^ 0x07
                    } else {
                        crc << 1
                    };
                }
                crc
            })
        }
        fn crc16(bytes: &[u8]) -> u16 {
            bytes.iter().fold(0u16, |mut crc, b| {
                crc ^= u16::from(*b) << 8;
                for _ in 0..8 {
                    crc = if crc & 0x8000 != 0 {
                        (crc << 1) ^ 0x8005
                    } else {
                        crc << 1
                    };
                }
                crc
            })
        }
        let mut out = b"fLaC".to_vec();
        // STREAMINFO, the last metadata block: block sizes 4096, frame sizes unknown.
        out.extend_from_slice(&[0x80, 0, 0, 34, 0x10, 0x00, 0x10, 0x00, 0, 0, 0, 0, 0, 0]);
        // 48000 Hz (20 bits) | channels - 1 (3) | bits - 1 (5) | total samples 0 = unknown (36).
        let packed: u64 = (48_000u64 << 44) | (15 << 36);
        out.extend_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&[0u8; 16]);
        for number in 0..blocks {
            // Sync, fixed blocksize; blocksize code 12 (4096), rate from STREAMINFO; mono, 16 bits.
            let mut frame = vec![0xFF, 0xF8, 0xC0, 0x08];
            // The frame number, UTF-8 coded.
            match number {
                0..0x80 => frame.push(number as u8),
                0x80..0x800 => frame.extend([0xC0 | (number >> 6) as u8, 0x80 | (number & 0x3F) as u8]),
                _ => frame.extend([
                    0xE0 | (number >> 12) as u8,
                    0x80 | ((number >> 6) & 0x3F) as u8,
                    0x80 | (number & 0x3F) as u8,
                ]),
            }
            frame.push(crc8(&frame));
            // A CONSTANT subframe.
            frame.push(0x00);
            frame.extend_from_slice(&value.to_be_bytes());
            let crc = crc16(&frame);
            frame.extend_from_slice(&crc.to_be_bytes());
            out.extend(frame);
        }
        out
    }

    /// KI-AU-027 (ADR-10256): a FLAC whose header states no length cannot be refused from its
    /// header, so the check decodes it, but only up to the desktop cap (4 s at 48 kHz, 192 000
    /// frames) plus one packet: the refusal names the count where the decode stopped. Before the
    /// fix the whole file was decoded first and the refusal named all of it (40 s here, 1 921 024
    /// frames).
    #[test]
    fn an_impulse_response_with_no_stated_length_stops_decoding_at_the_tier_cap() {
        let bytes = flac_unsized(469, 1000);
        let header = regia_audio::probe_sound_header(&bytes, "ir").expect("a readable FLAC");
        assert_eq!(
            (header.sample_rate, header.frames),
            (48_000, None),
            "the fixture states no length"
        );
        let text = check_impulse_response(&bytes)
            .expect_err("40 s is past every tier")
            .to_string();
        assert!(text.contains("ir_too_long"), "{text}");
        let frames: usize = text
            .split("has ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("a frame count in {text}"));
        let cap = regia_audio::ConvolutionTier::Desktop.max_ir_frames(48_000);
        assert!(
            frames > cap && frames <= cap + 4096 + 1,
            "the decode stops one packet past the {cap}-frame cap, not after the whole file: {text}"
        );
        // Within the cap the same file kind still passes (2 s of a non-silent constant).
        check_impulse_response(&flac_unsized(23, 1000)).expect("a 2 s unsized IR passes");
    }

    #[test]
    fn ambience_files_are_validated_at_cook() {
        let dir = regia_test_utils::unique_temp_dir("ambience-cook");
        let good = dir.join("glade.ambience.ron");
        let text = include_str!("../../../docs/formats/glade.ambience.ron");
        std::fs::write(&good, text).expect("write");
        assert!(is_ambience(&good));
        assert!(!is_ambience(&dir.join("glade.music.ron")));
        let (_, _, payload) = cook_ambience(&good, text.as_bytes()).expect("cooks");
        assert_eq!(payload, text.as_bytes());
        let bad = dir.join("broken.ambience.ron");
        let broken = "( version: 1, name: \"x\", one_shots: [( name: \"a\", sounds: [], interval_secs: (1.0, 2.0), distance_m: (1.0, 2.0) )] )";
        std::fs::write(&bad, broken).expect("write");
        let error = cook_ambience(&bad, broken.as_bytes()).expect_err("no sounds");
        assert!(error.to_string().contains("ambience_invalid"), "{error}");
    }

    #[test]
    fn settings_parse_and_fall_back() {
        assert_eq!(
            AudioImporterSettings::from_meta_string(None),
            (AudioImporterSettings::default(), None)
        );
        let (s, p) = AudioImporterSettings::from_meta_string(Some("(normalize: Some(false))"));
        assert!(!s.normalize() && p.is_none());
        let (s, p) = AudioImporterSettings::from_meta_string(Some("(target_lufs: Some(-18.0))"));
        assert_eq!(s.target_lufs, Some(-18.0));
        assert!(s.normalize() && p.is_none());
        let (s, p) = AudioImporterSettings::from_meta_string(Some("(target_lufs: Some(5.0))"));
        assert_eq!(s, AudioImporterSettings::default());
        assert!(p.expect("problem").contains("outside"));
        let (s, p) = AudioImporterSettings::from_meta_string(Some("(normalize: maybe)"));
        assert_eq!(s, AudioImporterSettings::default());
        assert!(p.is_some());
    }

    #[test]
    fn the_policy_file_is_optional_and_checked() {
        let root = regia_test_utils::unique_temp_dir("loudness-policy");
        assert_eq!(load_loudness_policy(&root), (LoudnessPolicy::default(), None));
        std::fs::write(root.join(LOUDNESS_CONFIG_FILE), "target_lufs = -16.0\n").expect("write");
        let (policy, problem) = load_loudness_policy(&root);
        assert_eq!(policy.target_lufs, -16.0);
        assert_eq!(
            policy.true_peak_ceiling_db,
            regia_audio::DEFAULT_TRUE_PEAK_CEILING_DB
        );
        assert!(problem.is_none());
        std::fs::write(root.join(LOUDNESS_CONFIG_FILE), "target_lufs = 4.0\n").expect("write");
        let (policy, problem) = load_loudness_policy(&root);
        assert_eq!(policy, LoudnessPolicy::default());
        assert!(problem.expect("problem").contains("outside"));
        std::fs::write(root.join(LOUDNESS_CONFIG_FILE), "target = -16.0\n").expect("write");
        assert!(
            load_loudness_policy(&root).1.is_some(),
            "unknown keys are refused"
        );
        let problem = load_loudness_policy(&root).1.expect("problem");
        assert!(problem.contains("audio_invalid_policy"), "{problem}");
        std::fs::write(
            root.join(LOUDNESS_CONFIG_FILE),
            "[classes.sfx]\nmax_decoded_bytes = 8\n",
        )
        .expect("write");
        let (policy, problem) = load_loudness_policy(&root);
        assert!(problem.is_none(), "{problem:?}");
        assert_eq!(policy, LoudnessPolicy::default());
        let file = load_delivery_file(&root);
        assert!(file.accepted());
        assert_eq!(
            file.classes
                .get(&SoundDeliveryClass::Sfx)
                .expect("sfx")
                .max_decoded_bytes,
            Some(8)
        );
        std::fs::write(root.join(LOUDNESS_CONFIG_FILE), "default_class = \"nope\"\n").expect("write");
        assert!(
            load_delivery_file(&root)
                .problem()
                .is_some_and(|p| p.contains("unknown"))
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn class_and_loop_stay_out_of_the_default_cook_key() {
        assert_eq!(cache_suffix(&AudioImporterSettings::default()), "");
        let ir = AudioImporterSettings {
            impulse_response: Some(true),
            ..AudioImporterSettings::default()
        };
        assert!(ir.is_impulse_response());
        assert_eq!(cache_suffix(&ir), "");
        let classed = AudioImporterSettings {
            class: Some(SoundDeliveryClass::Dialogue),
            ..AudioImporterSettings::default()
        };
        assert_eq!(cache_suffix(&classed), ";class=dialogue");
        let impulse = AudioImporterSettings {
            class: Some(SoundDeliveryClass::Impulse),
            ..AudioImporterSettings::default()
        };
        assert!(impulse.is_impulse_response());
        assert_eq!(cache_suffix(&impulse), ";class=impulse");
        let partial = AudioImporterSettings {
            normalize: Some(false),
            class: Some(SoundDeliveryClass::Sfx),
            ..AudioImporterSettings::default()
        };
        let text = partial.to_partial_ron();
        assert_eq!(text, "(normalize: Some(false), class: Some(sfx))");
        let (parsed, problem) = AudioImporterSettings::from_meta_string(Some(&text));
        assert!(problem.is_none(), "{problem:?}");
        assert_eq!(parsed.normalize, Some(false));
        assert_eq!(parsed.class, Some(SoundDeliveryClass::Sfx));
        assert_eq!(
            AudioImporterSettings::default().to_partial_ron(),
            "(normalize: Some(true))"
        );
        let looped = AudioImporterSettings {
            loop_start_secs: Some(0.5),
            loop_end_secs: Some(0.1),
            ..AudioImporterSettings::default()
        };
        assert_eq!(looped.without_loop().to_partial_ron(), "(normalize: Some(true))");
    }

    #[test]
    fn audio_extensions() {
        for ext in ["wav", "ogg", "flac", "mp3"] {
            assert!(is_audio_extension(ext));
        }
        assert!(!is_audio_extension("png"));
    }
}
